// SPDX-License-Identifier: MIT

//! `wlr-output-management-unstable-v1`: lets `wlr-randr`, `kanshi`,
//! `shikane` and `wdisplays` query the output layout (heads, modes,
//! position, scale, transform, adaptive sync) and request changes to it.
//!
//! Smithay's vendored revision ships no server module for this protocol, so
//! -- like `gamma_control` and `foreign_toplevel` -- it is hand-written here
//! on the raw `wayland-protocols-wlr` bindings. The blanket
//! `delegate_dispatch2!` (handlers/mod.rs) covers only Smithay's own
//! dispatch2 user-data, so all `GlobalDispatch`/`Dispatch` impls live here.
//!
//! ## Heads versus enabled outputs
//!
//! `Space::outputs()` keeps meaning "enabled and rendering". Every head the
//! compositor knows about -- including disabled ones -- is registered in
//! [`OutputManagementState::heads_all`] through
//! [`MindeState::output_management_add_output`] /
//! [`MindeState::output_management_remove_output`] (called by the backends
//! when a connector/window appears or goes away). A head is *enabled* iff
//! the space contains its output, so a disabled head stays advertised (with
//! `enabled = 0` and its mode list) instead of being `finished()`.
//!
//! ## Reconciliation with the Scheme head model
//!
//! The compositor's outputs are the single source of truth. Queries read
//! straight from each [`Output`]. An accepted configuration is applied by
//! [`MindeState::apply_output_configuration`] (shared with the Scheme
//! primitive of a later stage): validation first with no side effects, then
//! per-head application with snapshots that are reverted in reverse order
//! if a backend refuses. While the per-head loop (and its revert) runs,
//! `applying_output_config` keeps the backends from advertising the
//! half-applied layout. On success the protocol call site runs
//! [`MindeState::update_usable_area`], which re-derives the usable-rect
//! head list, hands it to Scheme (`handle-heads-change!`) exactly as a
//! hotplug or resize would -- both only when the respective state
//! actually changed, so a re-applied identical profile stays silent --
//! and re-advertises to bound managers. External changes we did not originate
//! (a winit resize, a DRM hotplug) reconcile the other way through
//! [`MindeState::output_management_refresh`].
//!
//! ## Policy
//!
//! Whether an external tool may reconfigure outputs is policy, so both
//! `test` and `apply` are gated on `guile::output_config_allowed()` (the
//! optional Scheme predicate `output-configuration-allowed?`, default
//! accept). Backend capabilities are honoured honestly: under winit the
//! output size is fixed by the host window, so a differing mode fails the
//! configuration rather than lying about success; adaptive sync is only
//! accepted where the backend reports support.

use std::sync::{Arc, Mutex};

use smithay::output::{Mode, Output, Scale};
use smithay::reexports::{
    wayland_protocols_wlr::output_management::v1::server::{
        zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
        zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
        zwlr_output_head_v1::{self, AdaptiveSyncState, ZwlrOutputHeadV1},
        zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
        zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
    },
    wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        backend::{ClientId, GlobalId, ObjectId},
        protocol::wl_output::Transform as WlTransform,
    },
};
use smithay::utils::{Logical, Point, Transform};

use crate::MindeState;

/// Environment variable that, when set to `1` at startup, lets a
/// configuration disable the last enabled head. Test-only: the nested winit
/// e2e has a single output and needs to exercise disable -> enable; a real
/// session must never end up with zero enabled heads.
pub const ALLOW_NO_HEADS_ENV: &str = "MINDE_OUTPUT_MGMT_ALLOW_NO_HEADS";

/// User data on a `ZwlrOutputHeadV1`: the compositor output it describes.
pub struct HeadData {
    output: Output,
}

/// User data on a `ZwlrOutputModeV1`: the mode it describes, so a later
/// `set_mode` referencing this resource can be resolved back to a [`Mode`].
pub struct ModeData {
    mode: Mode,
    head: ZwlrOutputHeadV1,
}

/// A single head's requested changes inside a configuration. Built by the
/// protocol (`enable_head`/`disable_head` + config-head requests) and, in a
/// later stage, by the Scheme `configure-output!` primitive.
#[derive(Clone, Debug)]
pub(crate) struct HeadChange {
    pub output: Output,
    pub enabled: bool,
    /// An advertised mode (from a `zwlr_output_mode_v1`).
    pub mode: Option<Mode>,
    /// A custom `(width, height, refresh_mHz)` mode.
    pub custom_mode: Option<(i32, i32, i32)>,
    pub position: Option<(i32, i32)>,
    pub scale: Option<f64>,
    pub transform: Option<WlTransform>,
    /// Requested adaptive-sync (VRR) state.
    pub adaptive_sync: Option<bool>,
}

impl HeadChange {
    /// A change that only enables/disables `output` and leaves everything
    /// else untouched.
    pub(crate) fn new(output: Output, enabled: bool) -> Self {
        HeadChange {
            output,
            enabled,
            mode: None,
            custom_mode: None,
            position: None,
            scale: None,
            transform: None,
            adaptive_sync: None,
        }
    }

    /// The mode this change asks for, resolving a custom mode to a [`Mode`].
    pub(crate) fn requested_mode(&self) -> Option<Mode> {
        self.mode.or_else(|| {
            self.custom_mode.map(|(w, h, r)| Mode {
                size: (w, h).into(),
                refresh: r,
            })
        })
    }
}

/// Why a configuration was rejected (or could not be applied).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutputConfigError(pub String);

impl OutputConfigError {
    fn new(msg: impl Into<String>) -> Self {
        OutputConfigError(msg.into())
    }
}

impl std::fmt::Display for OutputConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What validation needs to know about one existing head. Decoupled from
/// the compositor so [`validate`] is unit-testable.
#[derive(Clone, Debug)]
pub(crate) struct HeadFacts {
    pub output: Output,
    /// Currently enabled (mapped in the space).
    pub enabled: bool,
    /// Backend-reported adaptive-sync state; `None` when unsupported.
    pub adaptive_sync: Option<bool>,
}

/// Effective per-head state used to classify what an apply changed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OutputSig {
    pub name: String,
    pub enabled: bool,
    pub mode: Option<(i32, i32, i32)>,
    pub scale: u64,
    pub transform: smithay::utils::Transform,
    pub location: (i32, i32),
    pub explicit: bool,
    pub powered: bool,
    pub adaptive_sync: Option<bool>,
}

/// Post-apply steps that must run, by the state each depends on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PostApplyWork {
    pub lock_presentation: bool,
    pub usable_area: bool,
    pub fractional_scales: bool,
    pub lock_surfaces: bool,
    pub pointer: bool,
    pub parked_gate: bool,
    pub redraw: bool,
}

impl PostApplyWork {
    const ALL: Self = Self {
        lock_presentation: true,
        usable_area: true,
        fractional_scales: true,
        lock_surfaces: true,
        pointer: true,
        parked_gate: true,
        redraw: true,
    };

    pub(crate) fn count(&self) -> u64 {
        [
            self.lock_presentation,
            self.usable_area,
            self.fractional_scales,
            self.lock_surfaces,
            self.pointer,
            self.parked_gate,
            self.redraw,
        ]
        .into_iter()
        .filter(|&b| b)
        .count() as u64
    }
}

/// Decide which post-apply steps the effective change requires. Unknown
/// prior state or a different head set runs everything.
pub(crate) fn classify_apply(before: Option<&[OutputSig]>, after: &[OutputSig]) -> PostApplyWork {
    let Some(before) = before else {
        return PostApplyWork::ALL;
    };
    if before.len() != after.len() || before.iter().zip(after).any(|(b, a)| b.name != a.name) {
        return PostApplyWork::ALL;
    }
    let mut work = PostApplyWork::default();
    for (b, a) in before.iter().zip(after) {
        let geometry = b.enabled != a.enabled
            || b.mode != a.mode
            || b.scale != a.scale
            || b.transform != a.transform
            || b.location != a.location;
        let power = b.powered != a.powered;
        let policy = b.explicit != a.explicit || b.adaptive_sync != a.adaptive_sync;
        work.lock_presentation |= geometry || power;
        work.usable_area |= geometry || policy;
        work.fractional_scales |= geometry;
        work.lock_surfaces |= geometry;
        work.pointer |= geometry;
        work.parked_gate |= geometry || power;
        work.redraw |= geometry || power || policy;
    }
    work
}

/// A validated [`HeadChange`]: `mode` is the mode to set (already resolved
/// for an enable-without-mode), `was_enabled` the pre-apply state.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedChange {
    pub change: HeadChange,
    /// The mode to apply, if any (`None` = keep the current one).
    pub mode: Option<Mode>,
    pub was_enabled: bool,
}

/// Pure validation of `changes` against `heads` (no side effects). Returns
/// the per-head resolved changes in request order.
///
/// Rules: every changed head must be known and appear once; an advertised
/// mode must be in the head's mode list; enabling a disabled head without
/// a mode picks its preferred (else current) mode; adaptive sync may only
/// be enabled where the backend supports it; the configuration must leave
/// at least one head enabled unless `allow_no_heads`. A no-op configuration
/// is fine. Settings may only accompany an enabled head.
pub(crate) fn validate(
    heads: &[HeadFacts],
    changes: &[HeadChange],
    allow_no_heads: bool,
) -> Result<Vec<ResolvedChange>, OutputConfigError> {
    let mut resolved: Vec<ResolvedChange> = Vec::with_capacity(changes.len());
    for change in changes {
        let Some(facts) = heads.iter().find(|h| h.output == change.output) else {
            return Err(OutputConfigError::new(
                "configuration references an unknown head",
            ));
        };
        if resolved.iter().any(|r| r.change.output == change.output) {
            return Err(OutputConfigError::new("head configured twice"));
        }
        if !change.enabled
            && (change.mode.is_some()
                || change.custom_mode.is_some()
                || change.position.is_some()
                || change.scale.is_some()
                || change.transform.is_some()
                || change.adaptive_sync.is_some())
        {
            return Err(OutputConfigError::new(
                "settings require an enabled head; pass #:enabled #t",
            ));
        }
        let mut mode = None;
        if change.enabled {
            if let Some(m) = change.mode {
                if !change.output.modes().contains(&m) {
                    return Err(OutputConfigError::new(
                        "requested mode is not advertised for this head",
                    ));
                }
                mode = Some(m);
            } else if let Some(m) = change.requested_mode() {
                if m.size.w <= 0 || m.size.h <= 0 {
                    return Err(OutputConfigError::new("custom mode has non-positive size"));
                }
                if m.refresh < 0 {
                    return Err(OutputConfigError::new("custom mode has negative refresh"));
                }
                // A custom mode that names an advertised mode (same size,
                // unspecified refresh or within 1 Hz -- e.g. 60 Hz for
                // a 59.94 Hz panel) is that mode; the backend then sees an
                // exact match and the output state stays coherent with the
                // mode list. Anything else stays custom for the backend to
                // accept or refuse.
                mode = Some(nearest_advertised_mode(&change.output, m).unwrap_or(m));
            } else if !facts.enabled {
                // EnableHead without a mode: preferred, else current.
                mode = change
                    .output
                    .preferred_mode()
                    .or(change.output.current_mode());
                if mode.is_none() {
                    return Err(OutputConfigError::new("head has no mode to enable with"));
                }
            }
            if let Some(s) = change.scale
                && s <= 0.0
            {
                return Err(OutputConfigError::new("scale must be positive"));
            }
            if change.adaptive_sync == Some(true) && facts.adaptive_sync.is_none() {
                return Err(OutputConfigError::new(
                    "adaptive sync is not supported on this head",
                ));
            }
        }
        resolved.push(ResolvedChange {
            change: change.clone(),
            mode,
            was_enabled: facts.enabled,
        });
    }

    let enabled_after = heads
        .iter()
        .filter(|h| {
            resolved
                .iter()
                .find(|r| r.change.output == h.output)
                .map(|r| r.change.enabled)
                .unwrap_or(h.enabled)
        })
        .count();
    if enabled_after == 0 && !allow_no_heads && !heads.is_empty() {
        return Err(OutputConfigError::new(
            "configuration would leave no enabled head",
        ));
    }
    Ok(resolved)
}

/// The advertised mode of `output` with the same size as `wanted` and the
/// nearest refresh within +-1000 mHz, if any. Unspecified refresh chooses
/// the preferred mode at that size, otherwise the highest refresh.
fn nearest_advertised_mode(output: &Output, wanted: Mode) -> Option<Mode> {
    if wanted.refresh == 0 {
        return output
            .preferred_mode()
            .filter(|mode| mode.size == wanted.size)
            .or_else(|| {
                output
                    .modes()
                    .into_iter()
                    .filter(|mode| mode.size == wanted.size)
                    .max_by_key(|mode| mode.refresh)
            });
    }
    output
        .modes()
        .into_iter()
        .filter(|m| m.size == wanted.size)
        .map(|m| (m.refresh.abs_diff(wanted.refresh), m))
        .filter(|(diff, _)| *diff <= 1000)
        .min_by_key(|(diff, _)| *diff)
        .map(|(_, m)| m)
}

/// Shared state of a `ZwlrOutputConfigurationV1` (mutated from its own and
/// its child config-head requests).
#[derive(Default)]
struct ConfigInner {
    serial: u32,
    heads: Vec<HeadChange>,
    /// Set once apply/test has been sent (further requests are errors).
    finished: bool,
    children: Vec<ObjectId>,
}

impl ConfigInner {
    fn check_pending(&self, config: &ZwlrOutputConfigurationV1) -> bool {
        if self.finished {
            config.post_error(
                zwlr_output_configuration_v1::Error::AlreadyUsed,
                "configuration already applied or tested",
            );
            false
        } else {
            true
        }
    }
}

/// User data on a `ZwlrOutputConfigurationV1`.
pub struct ConfigData {
    inner: Arc<Mutex<ConfigInner>>,
}

/// User data on a `ZwlrOutputConfigurationHeadV1`.
pub struct ConfigHeadData {
    inner: Arc<Mutex<ConfigInner>>,
    output: Output,
    head: ZwlrOutputHeadV1,
    config: Weak<ZwlrOutputConfigurationV1>,
}

/// The identity properties last advertised for a head, so a refresh can
/// re-send only what changed (and rebuild the mode objects on a mode-list
/// change).
#[derive(Clone, PartialEq)]
struct HeadSnapshot {
    name: String,
    description: String,
    size: smithay::utils::Size<i32, smithay::utils::Raw>,
    make: String,
    model: String,
    serial_number: String,
    modes: Vec<Mode>,
    preferred: Option<Mode>,
}

impl HeadSnapshot {
    fn of(output: &Output) -> Self {
        let phys = output.physical_properties();
        HeadSnapshot {
            name: output.name(),
            description: head_description(output),
            size: phys.size,
            make: phys.make,
            model: phys.model,
            serial_number: phys.serial_number,
            modes: output.modes(),
            preferred: output.preferred_mode(),
        }
    }
}

/// Per-head resources created for one bound manager.
struct HeadState {
    output: Output,
    resource: ZwlrOutputHeadV1,
    modes: Vec<(Mode, ZwlrOutputModeV1)>,
    snapshot: HeadSnapshot,
}

/// One bound `zwlr_output_manager_v1` and the head/mode resources created
/// for it.
struct ManagerState {
    manager: ZwlrOutputManagerV1,
    heads: Vec<HeadState>,
}

/// `wlr-output-management` global state, held in
/// `MindeState::output_management`.
pub struct OutputManagementState {
    global: GlobalId,
    managers: Vec<ManagerState>,
    serial: u32,
    /// Every known head, enabled or not, in registration order.
    heads_all: Vec<Output>,
    /// The protocol-visible state last advertised by
    /// [`MindeState::output_management_refresh`], so callers can skip a
    /// refresh (and its serial bump) when nothing a client sees changed.
    advertised: Vec<HeadProtoState>,
    /// [`ALLOW_NO_HEADS_ENV`] was set at startup.
    allow_no_heads: bool,
}

impl OutputManagementState {
    /// [`GlobalId`] getter (parity with the Smithay-provided states).
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// Every known head (enabled or not), in registration order.
    pub fn heads_all(&self) -> &[Output] {
        &self.heads_all
    }
}

/// Creates the manager global (version 4) and returns the state.
pub fn init_output_management(dh: &DisplayHandle) -> OutputManagementState {
    let global = dh.create_global::<MindeState, ZwlrOutputManagerV1, ()>(4, ());
    let allow_no_heads = std::env::var(ALLOW_NO_HEADS_ENV).as_deref() == Ok("1");
    if allow_no_heads {
        tracing::warn!(
            "{ALLOW_NO_HEADS_ENV}=1: output configurations may disable every head (test only)"
        );
    }
    OutputManagementState {
        global,
        managers: Vec::new(),
        serial: 0,
        heads_all: Vec::new(),
        advertised: Vec::new(),
        allow_no_heads,
    }
}

/// wl_output transform -> smithay transform (the reverse conversion Smithay
/// only provides one way).
fn wl_to_transform(t: WlTransform) -> Transform {
    match t {
        WlTransform::Normal => Transform::Normal,
        WlTransform::_90 => Transform::_90,
        WlTransform::_180 => Transform::_180,
        WlTransform::_270 => Transform::_270,
        WlTransform::Flipped => Transform::Flipped,
        WlTransform::Flipped90 => Transform::Flipped90,
        WlTransform::Flipped180 => Transform::Flipped180,
        WlTransform::Flipped270 => Transform::Flipped270,
        _ => Transform::Normal,
    }
}

/// The description advertised for a head. (A later stage swaps the body
/// for the EDID-derived "Make Model Serial" string.)
fn head_description(output: &Output) -> String {
    // wlroots format "Make Model Serial" from EDID (udev), else the
    // output name; this is the string kanshi/shikane profiles match.
    crate::edid::output_description(output)
}

/// Protocol scale (f64) -> Smithay scale, integer where exact.
fn to_scale(s: f64) -> Scale {
    if s.fract() == 0.0 {
        Scale::Integer(s as i32)
    } else {
        Scale::Fractional(s)
    }
}

/// Pre-apply state of one head, restored on failure.
struct HeadBackup {
    output: Output,
    mode: Option<Mode>,
    location: Point<i32, Logical>,
    scale: Scale,
    transform: Transform,
    enabled: bool,
    adaptive_sync: Option<bool>,
    /// Whether the position was already explicit, so a revert can hand a
    /// head this configuration positioned back to the auto layout.
    position_explicit: bool,
}

/// Everything wlr-output-management advertises about one head:
/// the identity properties plus the mutable state `send_head_state`
/// sends. [`MindeState::update_usable_area`] compares snapshots of this
/// to decide whether a refresh (with its serial bump and `done`) must be
/// sent at all -- a usable-rect change alone is invisible to the
/// protocol and must not make daemons re-evaluate.
#[derive(Clone, PartialEq)]
pub(crate) struct HeadProtoState {
    // Replacing an Output also replaces its protocol resources, even if
    // its name, properties and layout happen to be identical.
    output: Output,
    identity: HeadSnapshot,
    enabled: bool,
    current_mode: Option<Mode>,
    position: (i32, i32),
    scale: f64,
    transform: Transform,
    adaptive_sync: Option<bool>,
}

/// The protocol-visible state of one head (pure; unit-testable).
fn head_proto_state(output: &Output, enabled: bool, adaptive_sync: Option<bool>) -> HeadProtoState {
    let loc = output.current_location();
    HeadProtoState {
        output: output.clone(),
        identity: HeadSnapshot::of(output),
        enabled,
        current_mode: output.current_mode(),
        position: (loc.x, loc.y),
        scale: output.current_scale().fractional_scale(),
        transform: output.current_transform(),
        adaptive_sync,
    }
}

impl MindeState {
    /// Registers `output` as a known head (call once the backend has created
    /// it, whether or not it is mapped) and re-advertises the layout.
    pub fn output_management_add_output(&mut self, output: &Output) {
        if !self.output_management.heads_all.contains(output) {
            self.output_management.heads_all.push(output.clone());
        }
        self.invalidate_lock_presentation();
        if !self.applying_output_config {
            self.output_management_refresh();
        }
    }

    /// Forgets `output` (connector gone / window closed) and re-advertises,
    /// which `finished()`s its head on every bound manager.
    pub fn output_management_remove_output(&mut self, output: &Output) {
        self.output_management.heads_all.retain(|o| o != output);
        self.invalidate_lock_presentation();
        if !self.applying_output_config {
            self.output_management_refresh();
        }
    }

    /// Every known head, in registration order.
    fn output_management_outputs(&self) -> Vec<Output> {
        self.output_management.heads_all.clone()
    }

    /// Whether `output` is enabled: mapped in the space.
    pub fn output_enabled(&self, output: &Output) -> bool {
        self.space.outputs().any(|o| o == output)
    }

    /// The backend's adaptive-sync (VRR) state for `output`: `Some(on)`
    /// where supported (udev, on a VRR-capable connector while the head is
    /// enabled), `None` where the backend cannot do it (winit; udev heads
    /// whose connector reports no VRR or that are disabled).
    pub fn output_adaptive_sync(&self, output: &Output) -> Option<bool> {
        self.udev_data.as_ref()?;
        self.udev_output_adaptive_sync(output)
    }

    /// Backend-specific part of applying one head change: mode set,
    /// enable/disable and adaptive sync where the backend can realize
    /// them. `change.mode` is already resolved (an enable-without-mode
    /// carries the preferred one; `custom_mode` is folded in). The generic
    /// caller has validated the change and runs [`Self::commit_head`]
    /// afterwards, which sets the output state and (un)maps the output in
    /// the space; `commit_head` is idempotent, so a backend whose
    /// enable/disable needs the output mapped and mode-bearing up front
    /// (udev: the CRTC is initialised from the output's current mode) may
    /// do that bookkeeping itself. `Err` reverts the whole configuration.
    fn backend_realize_head(&mut self, output: &Output, change: &HeadChange) -> Result<(), String> {
        if self.udev_data.is_none() {
            return crate::winit::realize_head(self, output, change);
        }
        self.udev_realize_head(output, change)
    }

    /// A Scheme-facing snapshot of every known head (disabled ones
    /// included) for `(wm-output-heads)`: identity, mode list and the
    /// current mode/position/scale/transform/enabled/adaptive-sync state.
    /// Pushed to the Guile layer by [`Self::output_management_refresh`].
    pub(crate) fn output_head_snapshot(&self) -> Vec<crate::guile::OutputHeadInfo> {
        let mode_tuple = |m: Mode| (m.size.w, m.size.h, m.refresh);
        self.output_management
            .heads_all
            .iter()
            .map(|o| {
                let phys = o.physical_properties();
                let loc = o.current_location();
                crate::guile::OutputHeadInfo {
                    name: o.name(),
                    enabled: self.output_enabled(o),
                    make: phys.make.clone(),
                    model: phys.model.clone(),
                    serial: phys.serial_number.clone(),
                    description: head_description(o),
                    current_mode: o.current_mode().map(mode_tuple),
                    preferred_mode: o.preferred_mode().map(mode_tuple),
                    position: (loc.x, loc.y),
                    scale: o.current_scale().fractional_scale(),
                    transform: o.current_transform(),
                    adaptive_sync: self.output_adaptive_sync(o),
                    modes: o.modes().into_iter().map(mode_tuple).collect(),
                }
            })
            .collect()
    }

    /// Facts about every known head, for [`validate`].
    fn head_facts(&self) -> Vec<HeadFacts> {
        self.output_management
            .heads_all
            .iter()
            .map(|o| HeadFacts {
                output: o.clone(),
                enabled: self.output_enabled(o),
                adaptive_sync: self.output_adaptive_sync(o),
            })
            .collect()
    }

    /// Validates `changes` and, unless `test_only`, applies them head by
    /// head, reverting every head already changed if a later one fails.
    /// Does *not* reflow the Scheme model or re-advertise: the caller runs
    /// the post-success sequence, [`MindeState::output_configuration_applied`].
    pub(crate) fn apply_output_configuration(
        &mut self,
        changes: &[HeadChange],
        test_only: bool,
    ) -> Result<(), OutputConfigError> {
        let facts = self.head_facts();
        let resolved = validate(&facts, changes, self.output_management.allow_no_heads)?;
        if test_only {
            return Ok(());
        }
        self.output_apply_before = Some(self.output_apply_signature());

        // Backends must not advertise the half-applied layout from inside
        // this loop (see `applying_output_config`); the caller's
        // post-success `output_configuration_applied` reports it once, and
        // a fully reverted failure changed nothing worth reporting.
        self.applying_output_config = true;
        let mut backups: Vec<HeadBackup> = Vec::with_capacity(resolved.len());
        let mut failure: Option<OutputConfigError> = None;
        for r in &resolved {
            let output = &r.change.output;
            backups.push(HeadBackup {
                output: output.clone(),
                mode: output.current_mode(),
                location: output.current_location(),
                scale: output.current_scale(),
                transform: output.current_transform(),
                enabled: r.was_enabled,
                adaptive_sync: self.output_adaptive_sync(output),
                position_explicit: self.position_is_explicit(output),
            });
            let mut change = r.change.clone();
            change.mode = r.mode;
            change.custom_mode = None;
            if let Err(msg) = self.backend_realize_head(output, &change) {
                failure = Some(OutputConfigError(msg));
                break;
            }
            self.commit_head(&change);
        }

        if let Some(err) = failure {
            // Reverse revert: last changed head first. The failed head's
            // backup is in the list too; restoring it is harmless.
            for b in backups.iter().rev() {
                let mut revert = HeadChange::new(b.output.clone(), b.enabled);
                revert.mode = b.mode;
                revert.position = Some((b.location.x, b.location.y));
                revert.adaptive_sync = b.adaptive_sync;
                if let Err(msg) = self.backend_realize_head(&b.output, &revert) {
                    tracing::warn!(%msg, output = %b.output.name(), "output config revert failed");
                }
                b.output.change_current_state(
                    b.mode,
                    Some(b.transform),
                    Some(b.scale),
                    Some(b.location),
                );
                if b.enabled {
                    self.space.map_output(&b.output, b.location);
                } else {
                    self.space.unmap_output(&b.output);
                    self.capture_output_removed(&b.output);
                }
                // A position this configuration set marked the head
                // explicit (`commit_head`); the revert takes that back so
                // a failed apply does not permanently exempt the head
                // from the auto layout.
                if !b.position_explicit {
                    self.mark_position_auto(&b.output);
                }
            }
            self.applying_output_config = false;
            self.output_apply_before = None;
            return Err(err);
        }
        self.applying_output_config = false;
        self.commit_udev_enable_intent(changes);
        // Closing a layer role or stopping a capture session cannot be
        // rolled back. Wait until every head succeeded, including when the
        // DRM hook already unmapped the output.
        for r in &resolved {
            if !r.change.enabled {
                self.close_output_layers(&r.change.output);
                self.capture_output_removed(&r.change.output);
            }
        }
        Ok(())
    }

    /// Effective state of every known head, compared before and after an
    /// apply (after backend realization and auto repack).
    pub(crate) fn output_apply_signature(&self) -> Vec<OutputSig> {
        self.output_management
            .heads_all()
            .iter()
            .map(|o| OutputSig {
                name: o.name(),
                enabled: self.output_enabled(o),
                mode: o.current_mode().map(|m| (m.size.w, m.size.h, m.refresh)),
                scale: o.current_scale().fractional_scale().to_bits(),
                transform: o.current_transform(),
                location: (o.current_location().x, o.current_location().y),
                explicit: self.position_is_explicit(o),
                powered: self.output_power_is_on(o),
                adaptive_sync: self.output_adaptive_sync(o),
            })
            .collect()
    }

    /// Generic part of applying one (already backend-realized) change:
    /// output state and space membership. Idempotent: re-applying values
    /// the backend hook already set is harmless, and unmapping an output
    /// the hook already unmapped is a no-op.
    fn commit_head(&mut self, change: &HeadChange) {
        let output = &change.output;
        if !change.enabled {
            self.space.unmap_output(output);
            return;
        }
        let new_transform = change.transform.map(wl_to_transform);
        let new_scale = change.scale.map(to_scale);
        let new_location: Option<Point<i32, Logical>> = change.position.map(|(x, y)| (x, y).into());
        if new_location.is_some() {
            self.mark_position_explicit(output);
        }
        output.change_current_state(change.mode, new_transform, new_scale, new_location);
        let mapped = self.output_enabled(output);
        if !mapped || change.position.is_some() {
            let loc = new_location.unwrap_or_else(|| output.current_location());
            self.space.map_output(output, loc);
        }
    }

    /// Creates the mode resources for `output` on `head` (sends `mode`,
    /// `size`, `refresh`, `preferred`), returning `(mode, resource)` pairs.
    fn advertise_modes(
        &self,
        dh: &DisplayHandle,
        client: &Client,
        head: &ZwlrOutputHeadV1,
        output: &Output,
    ) -> Vec<(Mode, ZwlrOutputModeV1)> {
        let version = head.version();
        let preferred = output.preferred_mode();
        let mut mode_resources = Vec::new();
        for mode in output.modes() {
            let Ok(mode_res) = client.create_resource::<ZwlrOutputModeV1, _, MindeState>(
                dh,
                version,
                ModeData {
                    mode,
                    head: head.clone(),
                },
            ) else {
                continue;
            };
            head.mode(&mode_res);
            mode_res.size(mode.size.w, mode.size.h);
            if mode.refresh != 0 {
                mode_res.refresh(mode.refresh);
            }
            if Some(mode) == preferred {
                mode_res.preferred();
            }
            mode_resources.push((mode, mode_res));
        }
        mode_resources
    }

    /// Sends the mutable per-head state: `enabled`, then (only when
    /// enabled) `current_mode`/`position`/`transform`/`scale`, and
    /// `adaptive_sync` on v4.
    fn send_head_state(&self, head: &HeadState) {
        let output = &head.output;
        let enabled = self.output_enabled(output);
        head.resource.enabled(enabled as i32);
        if enabled {
            if let Some(mode) = output.current_mode()
                && let Some((_, res)) = head.modes.iter().find(|(m, _)| *m == mode)
            {
                head.resource.current_mode(res);
            }
            let loc = output.current_location();
            head.resource.position(loc.x, loc.y);
            head.resource.transform(output.current_transform().into());
            head.resource
                .scale(output.current_scale().fractional_scale());
        }
        if head.resource.version() >= 4 {
            let vrr = match self.output_adaptive_sync(output) {
                Some(true) => AdaptiveSyncState::Enabled,
                _ => AdaptiveSyncState::Disabled,
            };
            head.resource.adaptive_sync(vrr);
        }
    }

    /// Creates head + mode resources for `output` on `manager` and sends all
    /// its properties. Returns the new [`HeadState`], or `None` if resource
    /// creation failed (dead client).
    fn advertise_head(
        &self,
        dh: &DisplayHandle,
        manager: &ZwlrOutputManagerV1,
        output: &Output,
    ) -> Option<HeadState> {
        let client = manager.client()?;
        let version = manager.version();
        let head = client
            .create_resource::<ZwlrOutputHeadV1, _, MindeState>(
                dh,
                version,
                HeadData {
                    output: output.clone(),
                },
            )
            .ok()?;
        manager.head(&head);

        let snapshot = HeadSnapshot::of(output);
        head.name(snapshot.name.clone());
        head.description(snapshot.description.clone());
        if snapshot.size.w != 0 || snapshot.size.h != 0 {
            head.physical_size(snapshot.size.w, snapshot.size.h);
        }
        let modes = self.advertise_modes(dh, &client, &head, output);
        if version >= 2 {
            head.make(snapshot.make.clone());
            head.model(snapshot.model.clone());
            head.serial_number(snapshot.serial_number.clone());
        }
        let state = HeadState {
            output: output.clone(),
            resource: head,
            modes,
            snapshot,
        };
        self.send_head_state(&state);
        Some(state)
    }

    /// Re-sends whatever identity properties of an existing head changed
    /// since it was last advertised (name, description, physical size,
    /// make/model/serial, mode list), then the mutable state.
    fn refresh_head(&self, dh: &DisplayHandle, client: &Client, head: &mut HeadState) {
        let now = HeadSnapshot::of(&head.output);
        let old = &head.snapshot;
        let res = &head.resource;
        if now.name != old.name {
            res.name(now.name.clone());
        }
        if now.description != old.description {
            res.description(now.description.clone());
        }
        if now.size != old.size && (now.size.w != 0 || now.size.h != 0) {
            res.physical_size(now.size.w, now.size.h);
        }
        if res.version() >= 2 {
            if now.make != old.make {
                res.make(now.make.clone());
            }
            if now.model != old.model {
                res.model(now.model.clone());
            }
            if now.serial_number != old.serial_number {
                res.serial_number(now.serial_number.clone());
            }
        }
        if now.modes != old.modes || now.preferred != old.preferred {
            for (_, m) in head.modes.drain(..) {
                m.finished();
            }
            head.modes = self.advertise_modes(dh, client, &head.resource, &head.output);
        }
        head.snapshot = now;
        self.send_head_state(head);
    }

    /// The protocol-visible state of every known head, in registration
    /// order.
    fn output_proto_snapshot(&self) -> Vec<HeadProtoState> {
        self.output_management
            .heads_all
            .iter()
            .map(|o| head_proto_state(o, self.output_enabled(o), self.output_adaptive_sync(o)))
            .collect()
    }

    /// Whether the protocol-visible head state diverged from what
    /// [`Self::output_management_refresh`] last advertised, i.e. whether
    /// a refresh would tell clients anything new.
    pub(crate) fn output_management_needs_refresh(&self) -> bool {
        self.output_proto_snapshot() != self.output_management.advertised
    }

    /// Re-advertises the current output layout to every bound manager,
    /// reconciling added/removed heads and changed head properties, then
    /// bumps the serial and sends `done`. Call after applying a
    /// configuration and after any external output change (resize, hotplug).
    pub fn output_management_refresh(&mut self) {
        self.refresh_capture_constraints();
        self.output_management.advertised = self.output_proto_snapshot();
        let outputs = self.output_management_outputs();
        let dh = self.display_handle.clone();
        crate::guile::set_output_heads(self.output_head_snapshot());
        self.output_management.serial = self.output_management.serial.wrapping_add(1);
        let serial = self.output_management.serial;

        // Take the managers out to avoid borrowing self while calling
        // advertise_head (which borrows &self).
        let mut managers = std::mem::take(&mut self.output_management.managers);
        for mgr in &mut managers {
            // Remove heads whose output is gone (not merely disabled).
            mgr.heads.retain(|h| {
                if outputs.contains(&h.output) {
                    true
                } else {
                    for (_, m) in &h.modes {
                        m.finished();
                    }
                    h.resource.finished();
                    false
                }
            });
            let client = mgr.manager.client();
            for output in &outputs {
                match mgr.heads.iter_mut().find(|h| &h.output == output) {
                    None => {
                        if let Some(head) = self.advertise_head(&dh, &mgr.manager, output) {
                            mgr.heads.push(head);
                        }
                    }
                    Some(head) => {
                        if let Some(client) = client.as_ref() {
                            self.refresh_head(&dh, client, head);
                        }
                    }
                }
            }
            mgr.manager.done(serial);
        }
        self.output_management.managers = managers;
    }
}

// zwlr_output_manager_v1

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for MindeState {
    fn bind(
        state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());
        let dh = state.display_handle.clone();
        let outputs = state.output_management_outputs();
        let mut heads = Vec::new();
        for output in &outputs {
            if let Some(head) = state.advertise_head(&dh, &manager, output) {
                heads.push(head);
            }
        }
        // Binding only observes the layout. Only refresh may advance the
        // serial, because it sends the new value to every existing manager.
        let serial = state.output_management.serial;
        manager.done(serial);
        state
            .output_management
            .managers
            .push(ManagerState { manager, heads });
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for MindeState {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_manager_v1::Request;
        match request {
            Request::CreateConfiguration { id, serial } => {
                let inner = Arc::new(Mutex::new(ConfigInner {
                    serial,
                    ..Default::default()
                }));
                data_init.init(id, ConfigData { inner });
            }
            Request::Stop => {
                manager.finished();
                state
                    .output_management
                    .managers
                    .retain(|m| &m.manager != manager);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, manager: &ZwlrOutputManagerV1, _data: &()) {
        state
            .output_management
            .managers
            .retain(|m| &m.manager != manager);
    }
}

// zwlr_output_head_v1 / zwlr_output_mode_v1 (read-only; only Release)

impl Dispatch<ZwlrOutputHeadV1, HeadData> for MindeState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _head: &ZwlrOutputHeadV1,
        request: zwlr_output_head_v1::Request,
        _data: &HeadData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // Only `release` (a destructor); nothing to do.
        let _ = request;
    }
}

impl Dispatch<ZwlrOutputModeV1, ModeData> for MindeState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _mode: &ZwlrOutputModeV1,
        request: zwlr_output_mode_v1::Request,
        _data: &ModeData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let _ = request;
    }
}

// zwlr_output_configuration_v1

impl Dispatch<ZwlrOutputConfigurationV1, ConfigData> for MindeState {
    fn request(
        state: &mut Self,
        _client: &Client,
        config: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &ConfigData,
        dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_configuration_v1::Request;
        match request {
            Request::EnableHead { id, head } => {
                let Some(head_data) = head.data::<HeadData>() else {
                    return;
                };
                let output = head_data.output.clone();
                // Initialize even when the request is rejected: leaving a
                // client-created resource uninitialized can panic dispatch.
                let child = data_init.init(
                    id,
                    ConfigHeadData {
                        inner: data.inner.clone(),
                        output: output.clone(),
                        head,
                        config: config.downgrade(),
                    },
                );
                let mut inner = data.inner.lock().unwrap();
                if !inner.check_pending(config) {
                    return;
                }
                if inner.heads.iter().any(|h| h.output == output) {
                    config.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyConfiguredHead,
                        "head already configured",
                    );
                    return;
                }
                inner.heads.push(HeadChange::new(output.clone(), true));
                inner.children.push(child.id());
            }
            Request::DisableHead { head } => {
                let Some(head_data) = head.data::<HeadData>() else {
                    return;
                };
                let output = head_data.output.clone();
                let mut inner = data.inner.lock().unwrap();
                if !inner.check_pending(config) {
                    return;
                }
                if inner.heads.iter().any(|h| h.output == output) {
                    config.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyConfiguredHead,
                        "head already configured",
                    );
                    return;
                }
                inner.heads.push(HeadChange::new(output, false));
            }
            Request::Apply | Request::Test => {
                let test_only = matches!(request, Request::Test);
                let changes = {
                    let mut inner = data.inner.lock().unwrap();
                    if !inner.check_pending(config) {
                        return;
                    }
                    inner.finished = true;
                    // Serial mismatch: the client's view is stale.
                    if inner.serial != state.output_management.serial {
                        config.cancelled();
                        return;
                    }
                    // This protocol describes a complete layout. Keep this
                    // check out of the shared validator, whose Scheme callers
                    // intentionally configure only selected heads.
                    if state
                        .output_management
                        .heads_all
                        .iter()
                        .any(|output| !inner.heads.iter().any(|head| &head.output == output))
                    {
                        config.post_error(
                            zwlr_output_configuration_v1::Error::UnconfiguredHead,
                            "configuration omits an output head",
                        );
                        return;
                    }
                    inner.heads.clone()
                };

                // Policy gate: a test must answer the same as an apply
                // would, so it is gated too.
                if !crate::guile::output_config_allowed() {
                    tracing::info!(
                        "wlr-output-management: configuration refused by output-configuration-allowed?"
                    );
                    config.failed();
                    return;
                }

                match state.apply_output_configuration(&changes, test_only) {
                    Ok(()) => {
                        config.succeeded();
                        if !test_only {
                            state.output_configuration_applied();
                        }
                    }
                    Err(reason) => {
                        tracing::info!(%reason, "wlr-output-management: rejected configuration");
                        config.failed();
                    }
                }
            }
            Request::Destroy => {
                let children = {
                    let mut inner = data.inner.lock().unwrap();
                    inner.finished = true;
                    std::mem::take(&mut inner.children)
                };
                for child in children {
                    let _ = dhandle.backend_handle().destroy_object::<Self>(&child);
                }
            }
            _ => {}
        }
    }
}

// zwlr_output_configuration_head_v1

impl Dispatch<ZwlrOutputConfigurationHeadV1, ConfigHeadData> for MindeState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        config_head: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &ConfigHeadData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_configuration_head_v1::Error;
        use zwlr_output_configuration_head_v1::Request;
        let mut inner = data.inner.lock().unwrap();
        let Ok(config) = data.config.upgrade() else {
            return;
        };
        if !inner.check_pending(&config) {
            return;
        }
        let Some(ph) = inner.heads.iter_mut().find(|h| h.output == data.output) else {
            return;
        };
        let already_set = match &request {
            Request::SetMode { .. } | Request::SetCustomMode { .. } => {
                ph.mode.is_some() || ph.custom_mode.is_some()
            }
            Request::SetPosition { .. } => ph.position.is_some(),
            Request::SetTransform { .. } => ph.transform.is_some(),
            Request::SetScale { .. } => ph.scale.is_some(),
            Request::SetAdaptiveSync { .. } => ph.adaptive_sync.is_some(),
            _ => false,
        };
        if already_set {
            config_head.post_error(Error::AlreadySet, "head property already set");
            return;
        }
        match request {
            Request::SetMode { mode } => {
                let Some(mode_data) = mode
                    .data::<ModeData>()
                    .filter(|mode| mode.head == data.head)
                else {
                    config_head.post_error(Error::InvalidMode, "mode does not belong to this head");
                    return;
                };
                ph.mode = Some(mode_data.mode);
            }
            Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                if width <= 0 || height <= 0 || refresh < 0 {
                    config_head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidCustomMode,
                        "custom mode dimensions must be positive and refresh non-negative",
                    );
                    return;
                }
                ph.custom_mode = Some((width, height, refresh));
            }
            Request::SetPosition { x, y } => ph.position = Some((x, y)),
            Request::SetTransform { transform } => {
                let Ok(transform) = transform.into_result() else {
                    config_head.post_error(Error::InvalidTransform, "invalid output transform");
                    return;
                };
                ph.transform = Some(transform);
            }
            Request::SetScale { scale } => {
                if scale <= 0.0 {
                    config_head.post_error(Error::InvalidScale, "scale must be positive");
                    return;
                }
                ph.scale = Some(scale);
            }
            Request::SetAdaptiveSync { state } => match state.into_result() {
                Ok(AdaptiveSyncState::Enabled) => ph.adaptive_sync = Some(true),
                Ok(AdaptiveSyncState::Disabled) => ph.adaptive_sync = Some(false),
                _ => {
                    config_head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidAdaptiveSyncState,
                        "invalid adaptive sync state",
                    );
                }
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::output::{PhysicalProperties, Subpixel};

    #[test]
    fn transform_roundtrip_matches_wl_output() {
        for t in [
            WlTransform::Normal,
            WlTransform::_90,
            WlTransform::_180,
            WlTransform::_270,
            WlTransform::Flipped,
            WlTransform::Flipped90,
            WlTransform::Flipped180,
            WlTransform::Flipped270,
        ] {
            let smithay: Transform = wl_to_transform(t);
            let back: WlTransform = smithay.into();
            assert_eq!(back, t);
        }
    }

    fn mode(w: i32, h: i32) -> Mode {
        Mode {
            size: (w, h).into(),
            refresh: 60_000,
        }
    }

    #[test]
    fn rejected_configuration_keeps_captures_of_restored_heads() {
        use crate::handlers::screencopy::{CaptureFrame, PendingCapture};

        if !crate::isolated_test::in_child(
            "handlers::output_management::tests::rejected_configuration_keeps_captures_of_restored_heads",
        ) {
            return;
        }
        crate::guile::boot();
        let mut event_loop = smithay::reexports::calloop::EventLoop::try_new().unwrap();
        let display = smithay::reexports::wayland_server::Display::new().unwrap();
        let mut state = MindeState::new(&mut event_loop, display).unwrap();
        let [kept, disabled] = [("kept", 0), ("disabled", 200)].map(|(name, x)| {
            let output = Output::new(
                name.into(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "test".into(),
                    model: "test".into(),
                    serial_number: name.into(),
                },
            );
            output.add_mode(mode(200, 150));
            output.add_mode(mode(400, 300));
            output.set_preferred(mode(200, 150));
            output.change_current_state(Some(mode(200, 150)), None, None, Some((x, 0).into()));
            state.space.map_output(&output, (x, 0));
            state.output_management_add_output(&output);
            output
        });
        let capture = |state: &mut MindeState, name: &str| {
            let path = crate::screenshot::directory().unwrap().join(name);
            state.pending_captures.push(PendingCapture::new(
                disabled.clone(),
                CaptureFrame::File {
                    destination: crate::screenshot::Destination::prepare(&path).unwrap(),
                    token: 1,
                    operation: crate::automation_dnd::AutomationOperation::Screenshot,
                    captured_window: None,
                    settle: None,
                    meta: Default::default(),
                    grid_step: None,
                    grid_origin: (0, 0),
                    zoom: 1,
                    scale: 1.0,
                },
                false,
                (0, 0).into(),
                (200, 150).into(),
            ));
        };

        // The disable is committed first. The nested backend then refuses
        // the valid mode change of the other head and the disable is rolled
        // back.
        let mut refused = HeadChange::new(kept.clone(), true);
        refused.mode = Some(mode(400, 300));
        capture(&mut state, "rejected.png");
        assert!(
            state
                .apply_output_configuration(
                    &[HeadChange::new(disabled.clone(), false), refused],
                    false
                )
                .is_err()
        );
        assert!(state.output_enabled(&disabled));
        assert_eq!(state.pending_captures.len(), 1);

        // A disable that succeeds retires them.
        state
            .apply_output_configuration(&[HeadChange::new(disabled.clone(), false)], false)
            .unwrap();
        assert!(!state.output_enabled(&disabled));
        assert!(state.pending_captures.is_empty());
    }

    fn head(name: &str, enabled: bool, vrr: Option<bool>) -> HeadFacts {
        let output = Output::new(
            name.to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "t".into(),
                model: "t".into(),
                serial_number: "t".into(),
            },
        );
        output.add_mode(mode(800, 600));
        output.set_preferred(mode(1280, 800));
        output.change_current_state(Some(mode(1280, 800)), None, None, Some((0, 0).into()));
        HeadFacts {
            output,
            enabled,
            adaptive_sync: vrr,
        }
    }

    #[test]
    fn noop_configuration_is_ok() {
        let heads = [head("a", true, None)];
        let change = HeadChange::new(heads[0].output.clone(), true);
        let r = validate(&heads, &[change], false).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].mode, None);
        // Empty configuration too.
        assert!(validate(&heads, &[], false).is_ok());
    }

    #[test]
    fn last_enabled_head_cannot_be_disabled_without_override() {
        let heads = [head("a", true, None), head("b", false, None)];
        let off = HeadChange::new(heads[0].output.clone(), false);
        assert!(validate(&heads, std::slice::from_ref(&off), false).is_err());
        assert!(validate(&heads, std::slice::from_ref(&off), true).is_ok());
        // Disabling one while enabling the other is fine.
        let on = HeadChange::new(heads[1].output.clone(), true);
        let r = validate(&heads, &[off, on], false).unwrap();
        // Enable without a mode resolves to the preferred one.
        assert_eq!(r[1].mode, Some(mode(1280, 800)));
    }

    #[test]
    fn unknown_mode_is_rejected() {
        let heads = [head("a", true, None)];
        let mut c = HeadChange::new(heads[0].output.clone(), true);
        c.mode = Some(mode(640, 480));
        assert!(validate(&heads, &[c.clone()], false).is_err());
        c.mode = Some(mode(800, 600));
        assert!(validate(&heads, &[c], false).is_ok());
    }

    #[test]
    fn custom_mode_resolves_to_a_nearby_advertised_mode() {
        let heads = [head("a", true, None)];
        let mut c = HeadChange::new(heads[0].output.clone(), true);
        // 800x600 is advertised at 60 Hz: 59.5 Hz custom lands on it.
        c.custom_mode = Some((800, 600, 59_500));
        let r = validate(&heads, &[c.clone()], false).unwrap();
        assert_eq!(r[0].mode, Some(mode(800, 600)));
        // Too far off (or another size): stays custom for the backend.
        c.custom_mode = Some((800, 600, 75_000));
        let r = validate(&heads, &[c.clone()], false).unwrap();
        assert_eq!(
            r[0].mode,
            Some(Mode {
                size: (800, 600).into(),
                refresh: 75_000
            })
        );
        c.custom_mode = Some((0, 600, 60_000));
        assert!(validate(&heads, &[c], false).is_err());
    }

    #[test]
    fn unspecified_refresh_prefers_preferred_then_highest_at_the_requested_size() {
        for enabled in [false, true] {
            let heads = [head("a", enabled, None)];
            let output = &heads[0].output;
            let fast = Mode {
                refresh: 144_000,
                ..mode(1280, 800)
            };
            output.change_current_state(Some(fast), None, None, None);
            let smaller = Mode {
                refresh: 75_000,
                ..mode(800, 600)
            };
            output.add_mode(smaller);
            let mut change = HeadChange::new(output.clone(), true);
            for (size, expected) in [((1280, 800), mode(1280, 800)), ((800, 600), smaller)] {
                change.custom_mode = Some((size.0, size.1, 0));
                let resolved = validate(&heads, &[change.clone()], false).unwrap();
                assert_eq!(resolved[0].mode, Some(expected));
            }
            // An explicit refresh still overrides the preferred choice.
            change.custom_mode = Some((1280, 800, 144_500));
            assert_eq!(
                validate(&heads, &[change.clone()], false).unwrap()[0].mode,
                Some(fast)
            );
            // Unknown sizes stay custom for the backend to accept or reject.
            change.custom_mode = Some((640, 480, 0));
            assert_eq!(
                validate(&heads, &[change.clone()], false).unwrap()[0].mode,
                change.requested_mode()
            );
        }
    }

    #[test]
    fn settings_cannot_be_discarded_on_a_disabled_head() {
        for enabled in [false, true] {
            let heads = [head("a", enabled, Some(false))];
            let off = HeadChange::new(heads[0].output.clone(), false);
            assert!(validate(&heads, std::slice::from_ref(&off), true).is_ok());
            for property in [
                "mode",
                "custom",
                "position",
                "scale",
                "transform",
                "adaptive-sync",
            ] {
                let mut change = off.clone();
                match property {
                    "mode" => change.mode = Some(mode(1280, 800)),
                    "custom" => change.custom_mode = Some((1280, 800, 0)),
                    "position" => change.position = Some((100, 20)),
                    "scale" => change.scale = Some(2.0),
                    "transform" => change.transform = Some(WlTransform::_90),
                    "adaptive-sync" => change.adaptive_sync = Some(false),
                    _ => unreachable!(),
                }
                let error = validate(&heads, &[change.clone()], true).unwrap_err();
                assert!(error.0.contains("#:enabled #t"), "{property}: {error}");
                change.enabled = true;
                assert!(validate(&heads, &[change], false).is_ok(), "{property}");
            }
        }
    }

    #[test]
    fn unknown_head_and_duplicate_are_rejected() {
        let heads = [head("a", true, None)];
        let other = head("b", true, None);
        let c = HeadChange::new(other.output.clone(), true);
        assert!(validate(&heads, &[c], false).is_err());
        let d = HeadChange::new(heads[0].output.clone(), true);
        assert!(validate(&heads, &[d.clone(), d], false).is_err());
    }

    #[test]
    fn custom_refresh_validation_and_matching_handle_integer_limits() {
        let heads = [head("a", true, None)];
        let output = &heads[0].output;
        let mut change = HeadChange::new(output.clone(), true);
        for refresh in [i32::MIN, -1, 0, i32::MAX] {
            change.custom_mode = Some((800, 600, refresh));
            assert_eq!(
                validate(&heads, &[change.clone()], false).is_ok(),
                refresh >= 0
            );
            assert_eq!(
                nearest_advertised_mode(output, change.requested_mode().unwrap()),
                (refresh == 0).then(|| mode(800, 600))
            );
        }
        // A backend-provided extreme must not wrap into a nearby match either.
        output.add_mode(Mode {
            size: (800, 600).into(),
            refresh: i32::MIN,
        });
        assert_eq!(
            nearest_advertised_mode(
                output,
                Mode {
                    size: (800, 600).into(),
                    refresh: i32::MAX
                }
            ),
            None
        );
    }

    #[test]
    fn proto_state_tracks_protocol_visible_changes_only() {
        let h = head("a", true, Some(false));
        let before = head_proto_state(&h.output, true, h.adaptive_sync);
        // Nothing changed: equal, so no refresh (and no serial bump)
        // would be sent. Layer-shell exclusive zones never appear here,
        // which is the point -- they cannot trigger a refresh.
        assert!(before == head_proto_state(&h.output, true, h.adaptive_sync));
        let replacement = head("a", true, Some(false));
        assert!(before != head_proto_state(&replacement.output, true, replacement.adaptive_sync));
        // Each protocol-visible property makes the snapshot differ.
        assert!(before != head_proto_state(&h.output, false, h.adaptive_sync));
        assert!(before != head_proto_state(&h.output, true, Some(true)));
        h.output
            .change_current_state(None, None, None, Some((10, 20).into()));
        assert!(before != head_proto_state(&h.output, true, h.adaptive_sync));
        let moved = head_proto_state(&h.output, true, h.adaptive_sync);
        h.output.change_current_state(
            None,
            Some(Transform::_90),
            Some(Scale::Fractional(1.5)),
            None,
        );
        assert!(moved != head_proto_state(&h.output, true, h.adaptive_sync));
    }

    #[test]
    fn adaptive_sync_requires_backend_support() {
        let heads = [head("a", true, None), head("b", true, Some(false))];
        let mut c = HeadChange::new(heads[0].output.clone(), true);
        c.adaptive_sync = Some(true);
        assert!(validate(&heads, &[c], false).is_err());
        let mut d = HeadChange::new(heads[1].output.clone(), true);
        d.adaptive_sync = Some(true);
        assert!(validate(&heads, &[d], false).is_ok());
        // Asking for "disabled" is always fine.
        let mut e = HeadChange::new(heads[0].output.clone(), true);
        e.adaptive_sync = Some(false);
        assert!(validate(&heads, &[e], false).is_ok());
    }

    fn sig(name: &str) -> OutputSig {
        OutputSig {
            name: name.into(),
            enabled: true,
            mode: Some((200, 150, 60_000)),
            scale: 1.0f64.to_bits(),
            transform: Transform::Normal,
            location: (0, 0),
            explicit: false,
            powered: true,
            adaptive_sync: None,
        }
    }

    #[test]
    fn unchanged_apply_runs_no_post_apply_step() {
        let heads = vec![sig("a"), sig("b")];
        let work = classify_apply(Some(&heads), &heads);
        assert_eq!(work, PostApplyWork::default());
        // Before this classifier every apply ran all steps.
        assert_eq!(PostApplyWork::ALL.count(), 7);
        assert_eq!(work.count(), 0);
        assert_eq!(classify_apply(None, &heads), PostApplyWork::ALL);
    }

    #[test]
    fn each_change_runs_only_dependent_steps() {
        let before = vec![sig("a")];
        let run = |f: fn(&mut OutputSig)| {
            let mut after = before.clone();
            f(&mut after[0]);
            classify_apply(Some(&before), &after)
        };
        let moved = run(|s| s.location = (10, 0));
        assert!(moved.usable_area && moved.pointer && moved.redraw);
        let scaled = run(|s| s.scale = 2.0f64.to_bits());
        assert!(scaled.fractional_scales && scaled.lock_surfaces);
        let power = run(|s| s.powered = false);
        assert!(power.parked_gate && power.lock_presentation && power.redraw);
        assert!(!power.usable_area && !power.pointer && !power.lock_surfaces);
        // Explicit-position intent alone still re-runs the layout.
        let explicit = run(|s| s.explicit = true);
        assert!(explicit.usable_area && explicit.redraw);
        assert!(!explicit.pointer && !explicit.fractional_scales);
        let mut after = before.clone();
        after.push(sig("b"));
        assert_eq!(classify_apply(Some(&before), &after), PostApplyWork::ALL);
    }
}
