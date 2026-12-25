// SPDX-License-Identifier: MIT

//! `ext-image-copy-capture-v1` + `ext-image-capture-source-v1` (screencopy).
//!
//! Output sources capture the desktop. Foreign toplevel sources only render
//! the selected window tree, even when its geometry matches the desktop.
//!
//! Both backends offer **shm** capture. The udev backend and opt-in
//! GPU-backed winit sessions also offer **dmabuf** capture.
//!
//! ## Flow
//!
//! A client creates an output capture source, then a capture session; we
//! answer with buffer constraints ([`MindeState::capture_constraints`]).
//! The client allocates a matching buffer, creates a frame, and requests
//! capture. We do not render synchronously -- capture must reflect a real
//! composited frame -- so [`ImageCopyCaptureHandler::frame`] just queues the
//! frame against its output. The next on-screen render for that output
//! ([`crate::winit`] redraw / [`crate::udev`] vblank-driven render) then calls
//! [`satisfy_output_captures`], which updates a shared capture scene and copies
//! it into pending buffers before signaling `ready`.
//!
//! Persistent damage tracking avoids unchanged renders/readbacks. Ext sessions
//! supply buffer damage; wlr copy-with-damage waits for a scene change. Capture
//! images and their bounded damage history are shared across matching requests.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

struct Streaming;

mod cache;
mod windows;
pub use cache::{CaptureCache, CaptureHistory};
pub use windows::WindowSources;
use windows::{Content, ContentKey, source_id};

use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, ExportMem, ImportAll, ImportMem, Offscreen, Renderer,
            damage::OutputDamageTracker, element::AsRenderElements, gles::GlesRenderbuffer,
        },
    },
    desktop::{Space, Window, layer_map_for_output},
    output::{Mode, Output},
    reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    utils::{
        Buffer as BufferCoords, Logical, Monotonic, Physical, Point, Rectangle, Scale, Size, Time,
        Transform,
    },
    wayland::{
        image_capture_source::{
            ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
            OutputCaptureSourceState,
        },
        image_copy_capture::{
            BufferConstraints, CaptureFailureReason, Frame, ImageCopyCaptureHandler,
            ImageCopyCaptureState, Session, SessionRef,
        },
        shell::wlr_layer::Layer as WlrLayer,
        shm::{shm_format_to_fourcc, with_buffer_contents_mut},
    },
};

use crate::MindeState;
use crate::render::{BorderBuffers, CursorState, MessageState, MindeRenderElements};

/// A capture frame queued against an output, awaiting the next render. Holds
/// either an `ext-image-copy-capture-v1` frame or a `wlr-screencopy-unstable-v1`
/// frame -- both flow through the same [`MindeState::pending_captures`] queue
/// and are satisfied by [`satisfy_output_captures`] after the next composite.
pub enum CaptureFrame {
    /// `ext-image-copy-capture-v1` frame (Smithay-driven).
    Ext(Frame),
    /// `wlr-screencopy-unstable-v1` frame (hand-written protocol).
    Wlr(crate::handlers::wlr_screencopy::WlrPending),
    /// `wm-screenshot` / trailing `send-input!` capture: render to an
    /// offscreen buffer and write a PNG. Completion is reported through the
    /// automation-result registry under `operation`.
    File {
        destination: crate::screenshot::Destination,
        token: crate::automation_dnd::AutomationToken,
        operation: crate::automation_dnd::AutomationOperation,
        captured_window: Option<u64>,
        settle: Option<crate::automation_dnd::SettleOutcome>,
        meta: crate::automation_dnd::AutomationMeta,
        grid_step: Option<u32>,
        grid_origin: (u32, u32),
        zoom: u32,
        scale: f64,
    },
}

fn fail_file_capture(
    token: crate::automation_dnd::AutomationToken,
    operation: crate::automation_dnd::AutomationOperation,
    settle: Option<crate::automation_dnd::SettleOutcome>,
    meta: crate::automation_dnd::AutomationMeta,
    locked: bool,
) {
    use crate::automation_dnd::{
        AutomationMeta, AutomationOperation, AutomationPhase, AutomationStatus, FailureReason,
        record_and_publish_meta,
    };
    let (status, reason) = if locked {
        (AutomationStatus::Cancelled, FailureReason::Locked)
    } else {
        (AutomationStatus::Failed, FailureReason::CaptureFailed)
    };
    let failure_meta = if operation == AutomationOperation::InputSequence {
        AutomationMeta {
            phase: Some(AutomationPhase::Capture),
            reason: Some(reason),
            completed_steps: meta.completed_steps,
            pointer_shape: None,
            text_input: None,
        }
    } else {
        AutomationMeta::default()
    };
    record_and_publish_meta(
        token,
        operation,
        status,
        None,
        if operation == AutomationOperation::InputSequence {
            settle
        } else {
            None
        },
        failure_meta,
    );
}

impl CaptureFrame {
    fn fail(self, reason: CaptureFailureReason) {
        self.fail_with_lock(reason, false);
    }

    fn fail_with_lock(self, reason: CaptureFailureReason, locked: bool) {
        match self {
            Self::Ext(frame) => frame.fail(reason),
            Self::Wlr(frame) => frame.fail(),
            Self::File {
                token,
                operation,
                settle,
                meta,
                ..
            } => fail_file_capture(token, operation, settle, meta, locked),
        }
    }
}

pub(super) type CaptureGeometry = (Option<Mode>, f64, Transform);

pub(super) fn capture_geometry(output: &Output) -> CaptureGeometry {
    (
        output.current_mode(),
        output.current_scale().fractional_scale(),
        output.current_transform(),
    )
}

/// A capture queued against an output, awaiting the next render.
pub struct PendingCapture {
    pub output: Output,
    pub frame: CaptureFrame,
    pub draw_cursor: bool,
    /// Top-left of the captured area in output-logical coords. `(0, 0)` for
    /// full-output captures (all ext frames, plain wlr `capture_output`); a
    /// non-zero origin comes from wlr `capture_output_region`, and shifts the
    /// whole scene so a sub-rectangle lands in a region-sized buffer.
    pub origin: Point<i32, Logical>,
    /// Physical size of the destination buffer.
    pub size: Size<i32, Physical>,
    content: Option<Content>,
    file_slot: Option<EncoderSlot>,
    geometry: CaptureGeometry,
    history: Option<CaptureHistory>,
}

type EncoderSlot = Arc<Mutex<crate::png::Encoder>>;

/// Each output owns its waiters, in request order. Servicing a head leaves
/// every other head's queue in place, including unchanged damage waiters.
#[derive(Default)]
pub struct PendingCaptures {
    by_output: HashMap<Output, Vec<PendingCapture>>,
    file_slots: [EncoderSlot; 4],
}

impl PendingCaptures {
    pub(crate) fn push(&mut self, mut capture: PendingCapture) {
        // The event loop is the sole producer. Each pending or running PNG
        // owns one clone until failure, cancellation, or encoder completion.
        if matches!(capture.frame, CaptureFrame::File { .. }) {
            let Some(slot) = self
                .file_slots
                .iter()
                .find(|slot| Arc::strong_count(slot) == 1)
            else {
                capture.frame.fail(CaptureFailureReason::Unknown);
                return;
            };
            capture.file_slot = Some(Arc::clone(slot));
        }
        self.by_output
            .entry(capture.output.clone())
            .or_default()
            .push(capture);
    }

    pub(crate) fn for_output(&self, output: &Output) -> &[PendingCapture] {
        self.by_output.get(output).map_or(&[], Vec::as_slice)
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&PendingCapture) -> bool) {
        self.by_output.retain(|_, captures| {
            captures.retain(&mut keep);
            !captures.is_empty()
        });
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_output.values().map(Vec::len).sum()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_output.is_empty()
    }
}

impl PendingCapture {
    fn variant(&self) -> (Option<ContentKey>, i32, i32, i32, i32, bool) {
        (
            self.content.as_ref().map(Content::key),
            self.origin.x,
            self.origin.y,
            self.size.w,
            self.size.h,
            self.draw_cursor,
        )
    }

    pub fn new(
        output: Output,
        frame: CaptureFrame,
        draw_cursor: bool,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
    ) -> Self {
        let geometry = capture_geometry(&output);
        let history = match &frame {
            CaptureFrame::Wlr(frame) => Some(frame.history.clone()),
            _ => None,
        };
        Self {
            output,
            frame,
            draw_cursor,
            origin,
            size,
            content: None,
            file_slot: None,
            geometry,
            history,
        }
    }
}

impl MindeState {
    pub(crate) fn enqueue_capture(&mut self, capture: PendingCapture) {
        if capture.content.is_some()
            && let Some((output, ping)) = &self.winit_redraw_ping
            && *output == capture.output
        {
            // A parked window can change while the host framebuffer is
            // completely static. Still respect winit's frame pacing.
            ping.ping();
        } else {
            self.schedule_redraw_outputs(std::slice::from_ref(&capture.output));
        }
        self.pending_captures.push(capture);
    }

    /// Service only isolated surface trees. Desktop captures and mixed
    /// batches need the normal render pass with its complete display list.
    pub(crate) fn capture_windows_offscreen(
        &mut self,
        renderer: &mut smithay::backend::renderer::gles::GlesRenderer,
        output: &Output,
    ) -> bool {
        let queue = self.pending_captures.for_output(output);
        if queue.is_empty()
            || queue.iter().any(|c| c.content.is_none())
            || !self.capture_output_available(output)
        {
            return false;
        }
        let Some(output_geo) = self.space.output_geometry(output) else {
            return false;
        };
        let _measurement = crate::timing::Measurement::start(crate::timing::Probe::Render);
        // Only space, scale and output geometry are used for window sources.
        let desktop = OutputScene {
            output,
            output_geo,
            space: &self.space,
            scale: Scale::from(output.current_scale().fractional_scale()),
            appearance: &self.appearance,
            caret: None,
            fullscreen: false,
            message: None,
            overlays: &[],
            guidance: None,
            focus: None,
            border_color: self.border_color,
        };
        let display = SceneElements {
            all: Vec::new(),
            cursor_end: 0,
        };
        satisfy_output_captures(
            renderer,
            &desktop,
            &display,
            smithay::utils::Clock::<Monotonic>::new().now(),
            &mut self.pending_captures,
            &mut self.capture_cache,
            &mut self.cursor_state,
            self.pointer_location,
        );
        let _ = self.display_handle.flush_clients();
        true
    }

    pub(crate) fn capture_output_available(&self, output: &Output) -> bool {
        !self.locked && self.output_enabled(output) && self.output_power_is_on(output)
    }

    fn capture_size(&self, output: &Output) -> Option<Size<i32, Physical>> {
        let size = self
            .space
            .output_geometry(output)?
            .size
            .to_physical_precise_round(output.current_scale().fractional_scale());
        (size.w > 0 && size.h > 0).then_some(size)
    }

    /// Complete requests before a lock or unavailable output can strand them.
    pub(crate) fn fail_pending_captures(
        &mut self,
        output: Option<&Output>,
        reason: CaptureFailureReason,
    ) {
        let locked = self.locked;
        self.capture_cache.clear(output);
        if let Some(output) = output {
            for capture in self
                .pending_captures
                .by_output
                .remove(output)
                .into_iter()
                .flatten()
            {
                capture.frame.fail_with_lock(reason, locked);
            }
        } else {
            for capture in self
                .pending_captures
                .by_output
                .drain()
                .flat_map(|(_, frames)| frames)
            {
                capture.frame.fail_with_lock(reason, locked);
            }
        }
    }

    pub(crate) fn capture_output_removed(&mut self, output: &Output) {
        self.fail_pending_captures(Some(output), CaptureFailureReason::Stopped);
        // Dropping an owned Session sends stopped and retires its active frames.
        self.capture_sessions.retain(|session| {
            source_id(&session.source()).is_some()
                || session
                    .source()
                    .user_data()
                    .get::<smithay::output::WeakOutput>()
                    .and_then(|weak| weak.upgrade())
                    .is_some_and(|source| &source != output)
        });
        self.refresh_share_indicator();
    }

    /// Called with the final layout after resize, hotplug or configuration.
    pub(crate) fn refresh_capture_constraints(&mut self) {
        let mut pending = std::mem::take(&mut self.pending_captures);
        pending.by_output.retain(|output, captures| {
            let available = self.capture_output_available(output);
            let geometry = capture_geometry(output);
            for capture in captures.extract_if(.., |c| !available || c.geometry != geometry) {
                capture.frame.fail(if available {
                    CaptureFailureReason::BufferConstraints
                } else {
                    CaptureFailureReason::Unknown
                });
            }
            !captures.is_empty()
        });
        self.pending_captures = pending;
        let sessions = std::mem::take(&mut self.capture_sessions);
        for session in sessions {
            if let Some(constraints) = self.capture_constraints(&session.source()) {
                session.update_constraints(constraints);
                self.capture_sessions.push(session);
            } else {
                session.stop();
            }
        }
        self.refresh_share_indicator();
    }
}

// ---------------------------------------------------------------------------
// Handler impls
// ---------------------------------------------------------------------------

impl ImageCaptureSourceHandler for MindeState {
    fn source_destroyed(&mut self, _source: ImageCaptureSource) {}
}

impl OutputCaptureSourceHandler for MindeState {
    fn output_capture_source_state(&mut self) -> &mut OutputCaptureSourceState {
        &mut self.output_capture_source_state
    }

    fn output_source_created(&mut self, source: ImageCaptureSource, output: &Output) {
        // Stash the (weak) output on the source so the constraints/frame
        // handlers can resolve it back to a mapped output.
        source.user_data().insert_if_missing(|| output.downgrade());
    }
}

impl ImageCopyCaptureHandler for MindeState {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.image_copy_capture_state
    }

    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        if self.locked {
            return None;
        }
        let size = if let Some(id) = source_id(source) {
            self.window_content(id)?.size
        } else {
            let output = source
                .user_data()
                .get::<smithay::output::WeakOutput>()
                .and_then(|weak| weak.upgrade())?;
            // Only capture outputs still mapped into the space (an unplugged
            // monitor's source lingers until the client drops it).
            if !self.space.outputs().any(|o| o == &output) {
                return None;
            }
            self.capture_size(&output)?
        };
        let size: Size<i32, BufferCoords> = (size.w, size.h).into();

        use smithay::reexports::wayland_server::protocol::wl_shm;
        let shm = vec![wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888];

        // A software renderer has no render node for DMA-BUF allocation.
        let dma = self.dmabuf_capture_constraints();

        Some(BufferConstraints { size, shm, dma })
    }

    fn new_session(&mut self, session: Session) {
        // The protocol state keeps the SessionRef alive; we only need the
        // owned Session to stay alive for the capture's duration, so hand it
        // to the state's session list by leaking it into the manager. Since
        // ImageCopyCaptureState already retains a SessionRef clone, dropping
        // the owned Session here would send `stopped`. Keep it parked.
        self.capture_sessions.push(session);
    }

    fn frame(&mut self, session: &SessionRef, frame: Frame) {
        // A single screenshot must neither flash a banner nor capture it.
        if session.user_data().get::<CaptureHistory>().is_some()
            && session.user_data().insert_if_missing(|| Streaming)
        {
            self.refresh_share_indicator();
        }
        if let Some(id) = source_id(&session.source()) {
            self.queue_window_frame(id, session, frame);
            return;
        }
        let Some(output) = session
            .source()
            .user_data()
            .get::<smithay::output::WeakOutput>()
            .and_then(|weak| weak.upgrade())
        else {
            frame.fail(CaptureFailureReason::Unknown);
            return;
        };
        if !self.capture_output_available(&output) {
            frame.fail(CaptureFailureReason::Unknown);
            return;
        }
        let Some(size) = self.capture_size(&output) else {
            frame.fail(CaptureFailureReason::Unknown);
            return;
        };
        session
            .user_data()
            .insert_if_missing(CaptureHistory::default);
        let mut capture = PendingCapture::new(
            output,
            CaptureFrame::Ext(frame),
            session.draw_cursor(),
            (0, 0).into(),
            size,
        );
        capture.history = session.user_data().get::<CaptureHistory>().cloned();
        self.enqueue_capture(capture);
    }

    fn session_destroyed(&mut self, session: SessionRef) {
        self.capture_sessions.retain(|s| *s != session);
        self.refresh_share_indicator();
    }

    fn frame_aborted(&mut self, frame: smithay::wayland::image_copy_capture::FrameRef) {
        self.pending_captures.retain(|capture| {
            !matches!(&capture.frame,
            CaptureFrame::Ext(pending) if pending == &frame)
        });
    }
}

// ---------------------------------------------------------------------------
// Scene assembly + buffer rendering
// ---------------------------------------------------------------------------

/// Space positions the window geometry (which may be inset from its
/// surface origin) at the mapped location. Both are live before refresh.
pub(crate) fn window_render_origin<E: smithay::desktop::space::SpaceElement + PartialEq>(
    space: &Space<E>,
    window: &E,
    output_geo: Rectangle<i32, Logical>,
    base: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Option<Point<i32, Physical>> {
    let loc = space.element_location(window)?;
    let geometry = window.geometry();
    Rectangle::new(loc, geometry.size)
        .overlaps(output_geo)
        .then(|| (loc - geometry.loc - base).to_physical_precise_round(scale))
}

/// The desktop state common to display and capture within one output pass.
/// Region captures use the same stacking and eligibility rules, translating
/// logical positions before rounding them to the destination's pixel grid.
pub(crate) struct OutputScene<'a> {
    pub caret: Option<&'a crate::caret::Caret>,
    pub output: &'a Output,
    pub output_geo: Rectangle<i32, Logical>,
    pub scale: Scale<f64>,
    pub fullscreen: bool,
    pub space: &'a Space<Window>,
    pub message: Option<&'a MessageState>,
    pub overlays: &'a [(Point<i32, Logical>, MessageState)],
    pub guidance: Option<&'a crate::guidance::Guidance>,
    pub focus: Option<Rectangle<i32, Logical>>,
    pub border_color: [f32; 4],
    pub appearance: &'a crate::render::Appearance,
}

/// Front-to-back, with the whole cursor tree (possibly empty) in a prefix.
pub(crate) struct SceneElements<E> {
    all: Vec<E>,
    cursor_end: usize,
}

impl<E> SceneElements<E> {
    pub(crate) fn remove_indicator(&mut self, shown: bool) {
        if shown {
            self.all.remove(self.cursor_end);
        }
    }

    pub(crate) fn view(&self, cursor: bool) -> &[E] {
        &self.all[if cursor { 0 } else { self.cursor_end }..]
    }

    fn for_capture(&self, origin: Point<i32, Logical>, cursor: bool) -> Option<&[E]> {
        (origin == (0, 0).into()).then(|| self.view(cursor))
    }
}

/// Smithay rounds the popup origin separately from the surface tree edges.
/// Allow a pixel on each side of the unrounded tree bounds. The supplied
/// root location already includes the compositor's own physical rounding.
fn intersects_capture(
    size: Size<i32, Physical>,
    root: Point<i32, Physical>,
    bounds: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> bool {
    let left = f64::from(root.x) + f64::from(bounds.loc.x) * scale.x;
    let top = f64::from(root.y) + f64::from(bounds.loc.y) * scale.y;
    let right = left + f64::from(bounds.size.w) * scale.x;
    let bottom = top + f64::from(bounds.size.h) * scale.y;
    let intersects = left - 1.0 < f64::from(size.w)
        && top - 1.0 < f64::from(size.h)
        && right + 1.0 > 0.0
        && bottom + 1.0 > 0.0;
    tracing::trace!(target: "minde::capture_region", intersects, "surface tree");
    intersects
}

impl OutputScene<'_> {
    /// Insert a local-only status message just below the pointer. Remove it
    /// after scanout preparation so recording a static screen stays static.
    pub(crate) fn show_indicator<R>(
        &self,
        elements: &mut SceneElements<MindeRenderElements<R>>,
        renderer: &mut R,
        indicator: Option<&MessageState>,
    ) -> bool
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let Some(indicator) = indicator else {
            return false;
        };
        let buffer = indicator.prepare(
            self.appearance.message,
            self.scale,
            (self.output_geo.size.w, self.output_geo.size.h),
        );
        let Some(element) =
            crate::render::overlay_element(renderer, &buffer, (8, 8).into(), self.scale)
        else {
            return false;
        };
        elements.all.insert(elements.cursor_end, element);
        true
    }

    pub(crate) fn elements<R>(
        &self,
        renderer: &mut R,
        region: Option<(Point<i32, Logical>, Size<i32, Physical>)>,
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        border_buffers: &mut BorderBuffers,
    ) -> SceneElements<MindeRenderElements<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let _assembly = crate::timing::Measurement::start(crate::timing::Probe::SceneAssembly);
        let scale = self.scale;
        let output_geo = self.output_geo;
        let origin = region.map_or((0, 0).into(), |(origin, _)| origin);
        // Every element is positioned relative to the output origin; shifting that
        // origin by the capture `origin` slides the whole scene so a sub-rectangle
        // (wlr region capture) lands at the top-left of the destination buffer.
        // Full-output captures pass `(0, 0)` and are unaffected.
        let base = output_geo.loc + origin;
        let mut all: Vec<MindeRenderElements<R>> = Vec::new();

        // Cursor at the current pointer location (only when this capture asked
        // for cursors and the pointer is over this output).
        if let Some((cursor_state, pointer_location)) = cursor
            && output_geo.to_f64().contains(pointer_location)
        {
            let hotspot = cursor_state.hotspot();
            let cursor_pos = pointer_location - base.to_f64();
            let cursor_phys = (cursor_pos - hotspot.to_f64())
                .to_physical(scale)
                .to_i32_round();
            cursor_state.append_elements(&mut all, renderer, cursor_phys, scale);
        }

        let cursor_end = all.len();
        if let Some(caret) = self.caret {
            caret.append(&mut all, base, output_geo, scale);
        }

        if let Some(guidance) = self.guidance {
            crate::render::hints::place_labels(output_geo, scale, guidance.drawings(self.output));
        }

        // Avoid obscuring pointing targets with their own prompt.
        if let Some(msg) = self.message {
            let msg = msg.prepare(
                self.appearance.message,
                scale,
                (output_geo.size.w, output_geo.size.h),
            );
            let position = crate::render::hints::message_position(
                output_geo,
                msg.size,
                scale,
                self.guidance
                    .into_iter()
                    .flat_map(|g| g.drawings(self.output)),
            );
            if let Some(elem) =
                crate::render::overlay_element(renderer, &msg, position - origin, scale)
            {
                all.push(elem);
            }
        }

        // Positioned overlays landing on this output.
        for (loc, msg) in self
            .overlays
            .iter()
            .filter(|(l, _)| output_geo.contains(*l))
        {
            let msg = msg.prepare(
                self.appearance.message,
                scale,
                (output_geo.size.w, output_geo.size.h),
            );
            if let Some(elem) = crate::render::overlay_element(renderer, &msg, *loc - base, scale) {
                all.push(elem);
            }
        }

        if let Some(guidance) = self.guidance {
            for drawing in guidance.drawings(self.output) {
                drawing.append(renderer, &mut all, output_geo, base, scale);
            }
        }

        // Front-to-back order matches hit-testing: higher levels first, newest
        // mapping first within each level. Borrowed iteration avoids partitions
        // and temporary element lists on every frame and capture.
        let layer_map = layer_map_for_output(self.output);
        let append_layers = |lower: bool,
                             renderer: &mut R,
                             out: &mut Vec<MindeRenderElements<R>>| {
            let levels = if lower {
                [WlrLayer::Bottom, WlrLayer::Background]
            } else {
                [WlrLayer::Overlay, WlrLayer::Top]
            };
            for level in levels {
                if self.fullscreen && level == WlrLayer::Top {
                    continue;
                }
                for surface in layer_map.layers_on(level).rev() {
                    let loc = layer_map
                        .layer_geometry(surface)
                        .map(|geo| geo.loc)
                        .unwrap_or_default()
                        - origin;
                    let physical = loc.to_physical_precise_round(scale);
                    if let Some((_, size)) = region
                        && !intersects_capture(size, physical, surface.bbox_with_popups(), scale)
                    {
                        continue;
                    }
                    out.extend(AsRenderElements::<R>::render_elements::<
                        MindeRenderElements<R>,
                    >(
                        surface, renderer, physical, scale, 1.0
                    ));
                }
            }
        };
        append_layers(false, renderer, &mut all);

        // Focus border around the selected frame.
        if let Some(geo) = self.focus
            && !self.fullscreen
            && geo.overlaps(output_geo)
        {
            let mut local = geo;
            local.loc -= base;
            border_buffers.append_elements(
                &mut all,
                local,
                scale,
                self.border_color,
                self.appearance.border_width,
            );
        }

        // Window surfaces, front-to-back (space yields back-to-front).
        for window in self.space.elements().rev() {
            let Some(phys_loc) = window_render_origin(self.space, window, output_geo, base, scale)
            else {
                continue;
            };
            // The X11 bbox describes only the root buffer, so keep its tree.
            if let Some((_, size)) = region
                && window.is_wayland()
                && !intersects_capture(size, phys_loc, window.bbox_with_popups(), scale)
            {
                continue;
            }
            all.extend(AsRenderElements::<R>::render_elements(
                window, renderer, phys_loc, scale, 1.0,
            ));
        }
        // Background/bottom layers under everything.
        append_layers(true, renderer, &mut all);
        tracing::trace!(target: "minde::capture_region", ?origin, elements = all.len(), "assembled");
        SceneElements { all, cursor_end }
    }
}

/// Protocol-independent result of copying a capture image.
pub enum FillOutcome {
    Ok(Vec<Rectangle<i32, BufferCoords>>),
    UnsupportedBuffer,
    RenderFailed,
}

/// Retain request order within each scene and first-seen order between scenes.
fn capture_groups(
    mut captures: Vec<PendingCapture>,
    geometry: CaptureGeometry,
) -> Vec<Vec<PendingCapture>> {
    for capture in captures.extract_if(.., |capture| capture.geometry != geometry) {
        capture.frame.fail(CaptureFailureReason::BufferConstraints);
    }
    let Some(first) = captures.first() else {
        return Vec::new();
    };
    let first_variant = first.variant();
    if captures[1..]
        .iter()
        .all(|capture| capture.variant() == first_variant)
    {
        // A single recorder (or multiple matching clients) can reuse the queue.
        return vec![captures];
    }
    let mut indices = HashMap::new();
    let mut groups: Vec<Vec<PendingCapture>> = Vec::new();
    for capture in captures {
        let index = *indices.entry(capture.variant()).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(capture);
    }
    groups
}

/// Update each distinct capture scene once, then fan it out to its clients.
/// Source damage and client buffer repair are independent: a fresh buffer
/// still needs all pixels even when the scene itself has not changed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn satisfy_output_captures<R>(
    renderer: &mut R,
    desktop: &OutputScene<'_>,
    display: &SceneElements<MindeRenderElements<R>>,
    time: Time<Monotonic>,
    pending: &mut PendingCaptures,
    cache: &mut CaptureCache,
    cursor_state: &mut CursorState,
    pointer_location: Point<f64, Logical>,
) where
    R: Renderer
        + ImportAll
        + ImportMem
        + ExportMem
        + Offscreen<GlesRenderbuffer>
        + Bind<Dmabuf>
        + smithay::backend::renderer::Blit,
    R::TextureId: Send + Clone + 'static,
    R::Error: Send + Sync + 'static,
{
    let output = desktop.output;
    let Some(mine) = pending.by_output.remove(output) else {
        return;
    };
    let geometry = capture_geometry(output);
    let context = renderer.context_id().erased();
    let groups = capture_groups(mine, geometry);
    if groups.is_empty() {
        return;
    }
    for captures in groups {
        let first = &captures[0];
        let key = cache::Key {
            content: first.content.as_ref().map(Content::key),
            output: output.clone(),
            geometry,
            output_geo: desktop.output_geo,
            origin: first.origin,
            size: first.size,
            cursor: first.draw_cursor,
            context: context.clone(),
        };
        let mut scene = cache.take(key, desktop.scale);
        let region;
        let isolated;
        let elements = if let Some(content) = &first.content {
            isolated = content.elements(
                desktop,
                renderer,
                first
                    .draw_cursor
                    .then_some((&mut *cursor_state, pointer_location)),
            );
            &isolated[..]
        } else {
            match display.for_capture(first.origin, first.draw_cursor) {
                Some(elements) => elements,
                None => {
                    region = desktop.elements(
                        renderer,
                        Some((first.origin, first.size)),
                        first
                            .draw_cursor
                            .then_some((&mut *cursor_state, pointer_location)),
                        &mut scene.borders,
                    );
                    region.view(first.draw_cursor)
                }
            }
        };
        let clear = if first.content.is_some() {
            [0., 0., 0., 1.]
        } else {
            desktop.appearance.background
        };
        if let Err(err) = scene.render(renderer, elements, clear) {
            tracing::warn!(%err, "screencopy: scene render failed");
            for capture in captures {
                capture.frame.fail(CaptureFailureReason::Unknown);
            }
            continue; // Never reuse a partially rendered image/damage history.
        }
        for capture in captures {
            let damage = match &capture.frame {
                CaptureFrame::File { .. } => Vec::new(),
                _ => scene.changed_since(capture.history.as_ref()),
            };
            // After a session's first frame the ext protocol lets a capture
            // wait for new content, like a damage-aware wlr copy. Completing
            // it at once would make a recorder request, and this output
            // render, at its own rate on a static screen. A buffer the
            // client marked as damaged still needs its repair now.
            let (client_damage, waits) = match &capture.frame {
                CaptureFrame::Ext(frame) => {
                    let repair = frame.damage();
                    let waits = repair.is_empty();
                    (repair, waits)
                }
                CaptureFrame::Wlr(frame) => (Vec::new(), frame.with_damage),
                CaptureFrame::File { .. } => (Vec::new(), false),
            };
            if damage.is_empty() && waits {
                pending.push(capture);
                continue;
            }
            match capture.frame {
                CaptureFrame::Ext(frame) => {
                    let repair = damage.iter().copied().chain(client_damage);
                    match scene.copy(renderer, &frame.buffer(), repair) {
                        FillOutcome::Ok(_) => {
                            scene.delivered(capture.history.as_ref());
                            frame.success(Transform::Normal, damage, time);
                        }
                        FillOutcome::UnsupportedBuffer => {
                            frame.fail(CaptureFailureReason::BufferConstraints)
                        }
                        FillOutcome::RenderFailed => frame.fail(CaptureFailureReason::Unknown),
                    }
                }
                CaptureFrame::Wlr(frame) => {
                    // wlr provides no buffer age/damage: every supplied buffer
                    // must receive the whole image, but shared CPU pixels need
                    // GPU readback only for the newly damaged source region.
                    let full = Rectangle::from_size((capture.size.w, capture.size.h).into());
                    let outcome = match scene.copy(renderer, &frame.buffer, [full]) {
                        FillOutcome::Ok(_) => {
                            scene.delivered(capture.history.as_ref());
                            FillOutcome::Ok(damage)
                        }
                        error => error,
                    };
                    frame.complete(outcome, time.into());
                }
                CaptureFrame::File {
                    destination,
                    token,
                    operation,
                    captured_window,
                    settle,
                    meta,
                    grid_step,
                    grid_origin,
                    zoom,
                    scale,
                } => {
                    use crate::automation_dnd::{AutomationStatus, record_and_publish_meta};
                    match scene.snapshot_bgra(renderer) {
                        Ok(mut pixels) => {
                            let size = capture.size;
                            let spawned = std::thread::Builder::new().name("minde-png".into()).spawn(move || {
                                let (mut width, mut height) = (size.w as u32, size.h as u32);
                                let effective_zoom = zoom.clamp(1, 4);
                                let scaled_buf = if effective_zoom > 1 {
                                    match crate::screenshot::upscale_bgra(
                                        &pixels,
                                        width,
                                        height,
                                        effective_zoom,
                                    ) {
                                        Some((buf, w, h)) => {
                                            width = w;
                                            height = h;
                                            Some(buf)
                                        }
                                        None => {
                                            fail_file_capture(token, operation, settle, meta, false);
                                            return;
                                        }
                                    }
                                } else {
                                    None
                                };
                                let mut owned_buf = scaled_buf;
                                if let Some(step) = grid_step {
                                    let buf = match owned_buf.as_mut() {
                                        Some(buf) => buf.as_mut_slice(),
                                        None => std::sync::Arc::make_mut(&mut pixels).as_mut_slice(),
                                    };
                                    crate::screenshot::overlay_grid_at(
                                        buf,
                                        width,
                                        height,
                                        scale,
                                        effective_zoom,
                                        step,
                                        grid_origin.0,
                                        grid_origin.1,
                                    );
                                }
                                let final_pixels: &[u8] = owned_buf
                                    .as_deref()
                                    .unwrap_or_else(|| pixels.as_slice());
                                let slot = capture.file_slot.expect("queued file capture has an encoder");
                                let mut encoder = slot.lock().unwrap_or_else(|e| e.into_inner());
                                let status = match destination.write_bgra(
                                    &mut encoder,
                                    width,
                                    height,
                                    final_pixels,
                                ) {
                                    Ok(()) => AutomationStatus::Done,
                                    Err(err) => {
                                        tracing::warn!(%err, path = %destination.path().display(), "wm-screenshot failed");
                                        AutomationStatus::Failed
                                    }
                                };
                                drop(encoder);
                                drop(slot);
                                if status == AutomationStatus::Done {
                                    record_and_publish_meta(
                                        token,
                                        operation,
                                        status,
                                        captured_window,
                                        settle,
                                        crate::automation_dnd::AutomationMeta {
                                            completed_steps: None,
                                            ..meta
                                        },
                                    );
                                } else {
                                    fail_file_capture(token, operation, settle, meta, false);
                                }
                            });
                            if let Err(error) = spawned {
                                tracing::warn!(%error, "wm-screenshot encoder unavailable");
                                fail_file_capture(token, operation, settle, meta, false);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(%err, "wm-screenshot readback failed");
                            fail_file_capture(token, operation, settle, meta, false);
                        }
                    }
                }
            }
        }
        cache.put(scene);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{
        output::{PhysicalProperties, Subpixel},
        reexports::{
            calloop::{EventLoop, ping::make_ping},
            wayland_server::Display,
        },
    };
    use std::{cell::Cell, rc::Rc, time::Duration};

    #[test]
    fn fractional_capture_culling_contains_separately_rounded_popup_edges() {
        // Compare the conservative reject test with the renderer's actual
        // two rounding steps, including negative and half-pixel offsets.
        let crop: Size<i32, Physical> = (64, 64).into();
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0].map(Scale::from) {
            for root in [-200, -100, -40, 0, 40, 100, 200] {
                for popup in -40..=40 {
                    for child in -2..=2 {
                        let origin = root + (f64::from(popup) * scale.x).round() as i32;
                        let start = (f64::from(origin) + f64::from(child) * scale.x).round() as i32;
                        let end =
                            (f64::from(origin) + f64::from(child + 40) * scale.x).round() as i32;
                        let keep = intersects_capture(
                            crop,
                            (root, 0).into(),
                            Rectangle::new((popup + child, 0).into(), (40, 40).into()),
                            scale,
                        );
                        assert!(keep || start >= crop.w || end <= 0);
                        if start >= crop.w + 2 || end <= -2 {
                            assert!(!keep);
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "GPU-free interleaved desktop scene traversal benchmark"]
    fn measure_shared_scene_assembly() {
        use std::{hint::black_box, time::Instant};
        let (space, [output]) = crate::space_bench::scene::<1>(128);
        let geo = space.output_geometry(&output).unwrap();
        // Use the real Smithay Space walk and live window origin lookup.
        // A located point stands in for each imported surface element.
        let assemble = |cursor: bool| {
            let mut all: Vec<Point<i32, Physical>> = Vec::new();
            if cursor {
                all.push((16, 24).into());
            }
            let cursor_end = all.len();
            all.extend(
                space
                    .elements()
                    .rev()
                    .filter_map(|w| window_render_origin(&space, w, geo, geo.loc, 1.5.into())),
            );
            SceneElements { all, cursor_end }
        };
        for (case, captures) in [
            ("display", &[][..]),
            ("one recorder", &[false][..]),
            // Identical recorders already share one capture key.
            ("two matching", &[false][..]),
            ("opposite cursor", &[false, true][..]),
        ] {
            let mut samples = [Vec::new(), Vec::new()];
            let mut visits = [0; 2];
            for round in 0..11 {
                for variant in [round % 2, 1 - round % 2] {
                    let mut assemblies = 0;
                    let start = Instant::now();
                    for _ in 0..1000 {
                        let display = assemble(variant == 1 && captures.contains(&true));
                        assemblies += 1;
                        black_box(display.view(false));
                        for &cursor in captures {
                            if variant == 0 {
                                black_box(assemble(cursor));
                                assemblies += 1;
                            } else {
                                black_box(display.for_capture((0, 0).into(), cursor).unwrap());
                            }
                        }
                    }
                    visits[variant] = assemblies / 1000;
                    samples[variant].push(start.elapsed().as_nanos() / 1000);
                }
            }
            assert_eq!(visits, [1 + captures.len(), 1]);
            for sample in &mut samples {
                sample.sort_unstable();
            }
            eprintln!(
                "scene {case}: {} -> {} assemblies, {} -> {} ns/frame (128 windows, median of 11 alternating rounds)",
                visits[0], visits[1], samples[0][5], samples[1][5]
            );
        }
    }

    #[test]
    fn nested_cursor_motion_wakes_only_a_cursor_consumer() {
        if !crate::isolated_test::in_child(
            "handlers::screencopy::tests::nested_cursor_motion_wakes_only_a_cursor_consumer",
        ) {
            return;
        }
        crate::guile::boot();
        let mut event_loop = EventLoop::try_new().unwrap();
        let mut state = MindeState::new(&mut event_loop, Display::new().unwrap()).unwrap();
        let output = Output::new(
            "nested".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: "test".into(),
            },
        );
        let destination = crate::screenshot::Destination::prepare(
            &crate::screenshot::directory().unwrap().join("cursor.png"),
        )
        .unwrap();
        let capture = |draw_cursor| {
            PendingCapture::new(
                output.clone(),
                CaptureFrame::File {
                    destination: destination.clone(),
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
                draw_cursor,
                (0, 0).into(),
                (8, 8).into(),
            )
        };
        // Queued captures reserve their encoder before framebuffer readback.
        // A worker holding the slot still counts after removal from the queue.
        let mut pending = PendingCaptures::default();
        for _ in 0..5 {
            pending.push(capture(false));
        }
        assert_eq!(pending.len(), 4);
        let running = pending
            .by_output
            .get_mut(&output)
            .unwrap()
            .pop()
            .unwrap()
            .file_slot;
        pending.push(capture(false));
        assert_eq!(pending.len(), 3);
        drop(running);
        pending.push(capture(false));
        assert_eq!(pending.len(), 4);
        let wakes = Rc::new(Cell::new(0));
        let observed = wakes.clone();
        let (ping, source) = make_ping().unwrap();
        event_loop
            .handle()
            .insert_source(source, move |_, _, _| observed.set(observed.get() + 1))
            .unwrap();
        state.winit_redraw_ping = Some((output.clone(), ping));
        let points = [(0., 0.).into(), (1., 1.).into()];
        for _ in 0..1000 {
            state.schedule_redraw_at(&points);
        }
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(wakes.get(), 0);
        // Run the actual enqueue path against two unrelated head identities.
        // An all-head wake here would ping the observed nested output.
        for name in ["other-1", "other-2"] {
            let other = Output::new(name.into(), output.physical_properties());
            state.enqueue_capture(PendingCapture::new(
                other,
                CaptureFrame::File {
                    destination: destination.clone(),
                    token: 2,
                    operation: crate::automation_dnd::AutomationOperation::Screenshot,
                    captured_window: None,
                    settle: None,
                    meta: Default::default(),
                    grid_step: None,
                    grid_origin: (0, 0),
                    zoom: 1,
                    scale: 1.0,
                },
                true,
                (0, 0).into(),
                (8, 8).into(),
            ));
        }
        state.schedule_redraw_at(&points);
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(
            wakes.get(),
            0,
            "neither captures nor cursor motion wake another head"
        );
        state.enqueue_capture(capture(false));
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(wakes.get(), 1, "initial capture always wakes the output");
        state.schedule_redraw_at(&points);
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(wakes.get(), 1, "a cursor-excluding waiter can stay asleep");
        state.enqueue_capture(capture(true));
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        state.schedule_redraw_at(&points);
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(wakes.get(), 3);
        state.pending_captures.retain(|_| false);
        state.locked = true;
        state.schedule_redraw_at(&points);
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(wakes.get(), 4);
        state.locked = false;
        state.schedule_redraw();
        event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
        assert_eq!(wakes.get(), 5, "desktop damage still wakes winit");
    }
}
