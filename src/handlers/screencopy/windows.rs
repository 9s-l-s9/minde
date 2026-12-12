// SPDX-License-Identifier: MIT

//! Capture a single surface tree. Output geometry is only used to choose a
//! render clock and scale. Never substitute the desktop for a lost target.
use super::*;
use smithay::{
    reexports::wayland_server::DisplayHandle,
    wayland::{
        foreign_toplevel_list::{
            ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
        },
        image_capture_source::{ToplevelCaptureSourceHandler, ToplevelCaptureSourceState},
    },
};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(super) enum Source {
    Window(u64),
    Presentation(u64),
}

pub(super) fn source_id(source: &ImageCaptureSource) -> Option<Source> {
    source.user_data().get::<Source>().copied()
}

struct Presentation {
    handle: ForeignToplevelHandle,
    generation: u64,
    selected: Option<u64>,
    size: Size<i32, Logical>,
}

pub struct WindowSources {
    list: ForeignToplevelListState,
    manager: ToplevelCaptureSourceState,
    handles: HashMap<u64, ForeignToplevelHandle>,
    presentation: Option<Presentation>,
    generation: u64,
    pub(crate) indicator: Option<MessageState>,
}

// The dmenu portal backend uses one line per entry. Titles are client input.
fn label(value: &str) -> String {
    value
        .chars()
        .take(240)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

impl WindowSources {
    pub(crate) fn new(dh: &DisplayHandle) -> Self {
        Self {
            list: ForeignToplevelListState::new::<MindeState>(dh),
            manager: ToplevelCaptureSourceState::new::<MindeState>(dh),
            handles: HashMap::new(),
            presentation: None,
            generation: 0,
            indicator: None,
        }
    }

    pub(crate) fn register(&mut self, id: u64, title: &str, app: &str) {
        let handle = self
            .list
            .new_toplevel::<MindeState>(label(title), label(app));
        handle.user_data().insert_if_missing(|| Source::Window(id));
        self.handles.insert(id, handle);
    }
    pub(crate) fn rename(&self, id: u64, title: &str, app: &str) {
        if let Some(handle) = self.handles.get(&id) {
            handle.send_title(&label(title));
            handle.send_app_id(&label(app));
            handle.send_done();
        }
    }

    fn selected(&self, source: Source) -> Option<u64> {
        match source {
            Source::Window(id) => Some(id),
            Source::Presentation(generation) => self
                .presentation
                .as_ref()
                .filter(|p| p.generation == generation)
                .and_then(|p| p.selected),
        }
    }
}

impl ForeignToplevelListHandler for MindeState {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.window_sources.list
    }
}
impl ToplevelCaptureSourceHandler for MindeState {
    fn toplevel_capture_source_state(&mut self) -> &mut ToplevelCaptureSourceState {
        &mut self.window_sources.manager
    }
    fn toplevel_source_created(
        &mut self,
        source: ImageCaptureSource,
        handle: ForeignToplevelHandle,
    ) {
        if !handle.is_closed()
            && let Some(id) = handle.user_data().get::<Source>()
        {
            source.user_data().insert_if_missing(|| *id);
        }
    }
}

// Include both the logical source and its current member in damage history.
// Neither two windows of equal size nor two successive slides may share pixels.
pub(super) type ContentKey = (Source, Option<u64>);
#[derive(Clone)]
pub(super) struct Content {
    key: ContentKey,
    output: Output,
    pub(super) size: Size<i32, Physical>,
    window: Option<Window>,
}

impl Content {
    pub(super) fn key(&self) -> ContentKey {
        self.key
    }

    pub(super) fn elements<R>(
        &self,
        desktop: &OutputScene<'_>,
        renderer: &mut R,
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
    ) -> Vec<MindeRenderElements<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let mut elements = Vec::new();
        let Some(window) = &self.window else {
            return elements;
        };
        let geometry = window.geometry();
        let scale = desktop.scale;
        if let Some((cursor, pos)) = cursor
            && let Some(bounds) = desktop.space.element_geometry(window)
            && bounds.to_f64().contains(pos)
            && desktop
                .space
                .element_under(pos)
                .is_some_and(|(w, _)| w == window)
        {
            let at = (pos - bounds.loc.to_f64() - cursor.hotspot().to_f64())
                .to_physical(scale)
                .to_i32_round();
            cursor.append_elements(&mut elements, renderer, at, scale);
        }
        let origin =
            (Point::<i32, Logical>::default() - geometry.loc).to_physical_precise_round(scale);
        elements.extend(AsRenderElements::<R>::render_elements(
            window, renderer, origin, scale, 1.0,
        ));
        elements
    }
}

impl MindeState {
    pub(crate) fn withdraw_frame(&mut self) {
        if let Some(old) = self.window_sources.presentation.take() {
            self.window_sources.list.remove_toplevel(&old.handle);
            self.retire_source(Source::Presentation(old.generation));
        }
    }

    // A prepared frame is exposed to the picker only, never to the tiler,
    // input focus or taskbars using wlr-foreign-toplevel-management.
    pub(crate) fn present_frame(&mut self, start: bool, selected: Option<u64>) {
        if start {
            self.withdraw_frame();
            if self.locked {
                return;
            }
            self.window_sources.generation += 1;
            let generation = self.window_sources.generation;
            let handle = self
                .window_sources
                .list
                .new_toplevel::<Self>("Minde Frame (live)", "minde.presentation");
            handle
                .user_data()
                .insert_if_missing(|| Source::Presentation(generation));
            self.window_sources.presentation = Some(Presentation {
                handle,
                generation,
                selected: None,
                size: (640, 360).into(),
            });
        }
        let Some(p) = &mut self.window_sources.presentation else {
            return;
        };
        p.selected = selected.filter(|id| self.windows.contains_key(id));
        if let Some(window) = p.selected.and_then(|id| self.windows.get(&id)) {
            let size = window.geometry().size;
            if !size.is_empty() {
                p.size = size;
            }
        }
        let generation = p.generation;
        self.update_window_source(Source::Presentation(generation));
    }

    pub(crate) fn close_window_source(&mut self, id: u64) {
        if let Some(handle) = self.window_sources.handles.remove(&id) {
            self.window_sources.list.remove_toplevel(&handle);
            self.retire_source(Source::Window(id));
        }
        if self
            .window_sources
            .presentation
            .as_ref()
            .is_some_and(|p| p.selected == Some(id))
        {
            self.present_frame(false, None);
        }
    }

    fn retire_source(&mut self, id: Source) {
        self.pending_captures
            .retain(|c| c.content.as_ref().is_none_or(|item| item.key.0 != id));
        let before = self.capture_sessions.len();
        self.capture_sessions
            .retain(|s| source_id(&s.source()) != Some(id));
        if before != self.capture_sessions.len() {
            self.refresh_share_indicator();
        }
    }

    pub(super) fn refresh_share_indicator(&mut self) {
        let mut kind = None;
        for session in &self.capture_sessions {
            if session.user_data().get::<Streaming>().is_none() {
                continue;
            }
            let text = match source_id(&session.source()) {
                Some(Source::Presentation(_)) => "Sharing frame",
                Some(Source::Window(_)) => "Sharing window",
                None => "Sharing screen",
            };
            kind = Some(if kind.is_none() || kind == Some(text) {
                text
            } else {
                "Sharing multiple sources"
            });
        }
        let previous = self.window_sources.indicator.take();
        self.window_sources.indicator = kind.map(|text| MessageState::new(text, 0, (360, 80)));
        if previous.is_some() || kind.is_some() {
            tracing::info!(
                sessions = self.capture_sessions.len(),
                "capture sessions changed"
            );
            self.schedule_redraw();
        }
    }

    pub(crate) fn stop_sharing(&mut self) {
        self.fail_pending_captures(None, CaptureFailureReason::Stopped);
        self.capture_sessions.clear();
        self.withdraw_frame();
        self.refresh_share_indicator();
    }

    pub(super) fn window_content(&self, source: Source) -> Option<Content> {
        if self.locked {
            return None;
        }
        let selected = self.window_sources.selected(source);
        let window = selected.and_then(|id| self.windows.get(&id)).cloned();
        let logical = match &window {
            Some(w) => w.geometry().size,
            None => {
                let p = self.window_sources.presentation.as_ref()?;
                if source != Source::Presentation(p.generation) {
                    return None;
                }
                p.size
            }
        };
        let bounds = window.as_ref().and_then(|w| self.space.element_geometry(w));
        let output = self
            .space
            .outputs()
            .filter(|o| self.capture_output_available(o))
            .max_by_key(|o| {
                bounds
                    .and_then(|b| b.intersection(self.space.output_geometry(o)?))
                    .map_or(0, |r| i64::from(r.size.w) * i64::from(r.size.h))
            })?
            .clone();
        let size = logical.to_physical_precise_round(output.current_scale().fractional_scale());
        if size.is_empty()
            || size.w > 16384
            || size.h > 16384
            || i64::from(size.w) * i64::from(size.h) > 33_554_432
        {
            return None;
        }
        Some(Content {
            key: (source, selected),
            output,
            size,
            window,
        })
    }

    pub(super) fn queue_window_frame(
        &mut self,
        source: Source,
        session: &SessionRef,
        frame: Frame,
    ) {
        let Some(content) = self.window_content(source) else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };
        if Self::update_window_size(session, content.size) {
            frame.fail(CaptureFailureReason::BufferConstraints);
            return;
        }
        session
            .user_data()
            .insert_if_missing(CaptureHistory::default);
        let mut capture = PendingCapture::new(
            content.output.clone(),
            CaptureFrame::Ext(frame),
            session.draw_cursor(),
            (0, 0).into(),
            content.size,
        );
        capture.history = session.user_data().get::<CaptureHistory>().cloned();
        capture.content = Some(content);
        self.enqueue_capture(capture);
    }

    fn update_window_size(session: &SessionRef, size: Size<i32, Physical>) -> bool {
        if let Some(mut constraints) = session.current_constraints()
            && (constraints.size.w, constraints.size.h) != (size.w, size.h)
        {
            constraints.size = (size.w, size.h).into();
            session.update_constraints(constraints);
            return true;
        }
        false
    }

    fn update_window_source(&mut self, source: Source) {
        if !self
            .capture_sessions
            .iter()
            .any(|s| source_id(&s.source()) == Some(source))
        {
            return;
        }
        let Some(content) = self.window_content(source) else {
            self.retire_source(source);
            return;
        };
        for s in &self.capture_sessions {
            if source_id(&s.source()) == Some(source) {
                Self::update_window_size(s, content.size);
            }
        }
        // A waiter may still refer to the previous member of this frame.
        let mut moved = Vec::new();
        self.pending_captures.by_output.retain(|_, queue| {
            for mut capture in queue.extract_if(.., |c| {
                c.content.as_ref().is_some_and(|item| item.key.0 == source)
            }) {
                if content.size != capture.size {
                    capture.frame.fail(CaptureFailureReason::BufferConstraints);
                    continue;
                }
                capture.geometry = capture_geometry(&content.output);
                capture.output = content.output.clone();
                capture.content = Some(content.clone());
                moved.push(capture);
            }
            !queue.is_empty()
        });
        for capture in moved {
            self.enqueue_capture(capture);
        }
    }

    pub(crate) fn captured_window(&self, window: &Window) -> bool {
        !self.capture_sessions.is_empty()
            && self.id_for_window(window).is_some_and(|id| {
                self.capture_sessions.iter().any(|s| {
                    source_id(&s.source()).and_then(|key| self.window_sources.selected(key))
                        == Some(id)
                })
            })
    }

    pub(crate) fn captured_commit(&mut self, window: &Window) {
        if !self.captured_window(window) {
            return;
        }
        if let Some(id) = self.id_for_window(window) {
            self.update_window_source(Source::Window(id));
            if let Some(p) = &self.window_sources.presentation
                && p.selected == Some(id)
            {
                self.update_window_source(Source::Presentation(p.generation));
            }
        }
    }
}
