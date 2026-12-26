// SPDX-License-Identifier: GPL-3.0-or-later

//! Typed commands crossing from Scheme policy to compositor state.

use super::output_config::OutputChangeSpec;

#[derive(Debug)]
pub enum WmCommand {
    Place {
        id: u64,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Focus {
        id: u64,
    },
    ClearFocus,
    PresentFrame {
        start: bool,
        selected: Option<u64>,
    },
    WithdrawFrame,
    StopSharing,
    Close {
        id: u64,
    },
    /// Rectangle selected by Scheme, including when its frame is empty.
    FocusRect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Message {
        text: String,
        timeout_ms: u64,
    },
    ClearMessage,
    BorderColor {
        rgba: [f32; 4],
    },
    ConfigureAppearance(Vec<super::AppearanceChange>),
    /// One-shot timer whose token indexes the Scheme-side thunk table.
    RunAfter {
        ms: u64,
        token: i64,
    },
    Fullscreen {
        id: u64,
        on: bool,
    },
    Kill {
        id: u64,
    },
    WarpPointer {
        x: i32,
        y: i32,
    },
    Paste,
    SetClipboard {
        text: String,
    },
    SetPrimary {
        text: String,
    },
    /// Float placement does not apply tiled states and raises the surface.
    PlaceFloat {
        id: u64,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Raise {
        id: u64,
    },
    SetFloating {
        id: u64,
        on: bool,
    },
    SendString {
        text: String,
        delay_ms: u64,
    },
    Click {
        button: u32,
        count: u32,
    },
    /// Hold `button` (1=left 2=middle 3=right) until `ButtonRelease`.
    ButtonPress {
        button: u32,
    },
    ButtonRelease {
        button: u32,
    },
    /// Press at (x1,y1), move in `steps` paced motion events, release at (x2,y2).
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        steps: u32,
    },
    SendKey {
        mods: u32,
        keysym: String,
    },
    PasteKey,
    Scroll {
        dx: f64,
        dy: f64,
    },
    /// Deferred screenshot (PNG); completion via the automation-result
    /// registry under `token`, like drop-files.
    Screenshot {
        destination: crate::screenshot::Destination,
        window_id: Option<u64>,
        token: u64,
        grid_step: Option<u32>,
        crop: Option<[i32; 4]>,
        zoom: u32,
    },
    /// Window-bound, paced input sequence with optional settle delay,
    /// adaptive quiet-settle budget, and trailing screenshot; completion via
    /// the automation-result registry.
    InputSequence {
        window_id: u64,
        steps: Vec<InputStep>,
        settle_ms: u64,
        wait_quiet_ms: u64,
        screenshot: Option<SequenceScreenshot>,
        token: u64,
    },
    Drop {
        x: i32,
        y: i32,
        source: crate::automation_dnd::AutomationDndSource,
    },
    WarpPointerRel {
        dx: i32,
        dy: i32,
    },
    SetKeyRepeat {
        on: bool,
    },
    SetKeyboardRepeat(crate::input::KeyboardRepeat),
    AddOverlay {
        x: i32,
        y: i32,
        text: String,
    },
    ClearOverlays,
    /// Reapply stored libinput rules to devices already present.
    ReapplyInputConfig,
    /// Spawn on the main thread; forking from Guile's REPL thread can wedge
    /// graphics libraries in the parent process.
    Spawn {
        argv: Vec<String>,
        token: Option<i64>,
    },
    /// Only plain data travels from the child waiter back to Guile.
    ChildExited {
        token: i64,
        status: Option<i32>,
    },
    /// `(wm-configure-output! name alist)`: apply an output change to the
    /// head called `name` through the same routine as the
    /// wlr-output-management protocol.
    ConfigureOutput {
        name: String,
        spec: OutputChangeSpec,
    },
    /// `(wm-set-keyboard-layout! spec)`: switch the active XKB layout
    /// group of the seat keyboard (see [`KeyboardLayoutSpec`]).
    SetKeyboardLayout {
        spec: KeyboardLayoutSpec,
    },
}

/// One window-relative input step inside [`WmCommand::InputSequence`].
#[derive(Debug)]
pub enum InputStep {
    Move {
        x: i32,
        y: i32,
    },
    Click {
        x: Option<i32>,
        y: Option<i32>,
        button: u32,
        count: u32,
    },
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        steps: u32,
    },
    Key {
        mods: u32,
        keysym: String,
    },
    Type {
        text: String,
        delay_ms: u64,
    },
    Replace {
        text: String,
        delay_ms: u64,
    },
    Paste,
    Scroll {
        x: Option<i32>,
        y: Option<i32>,
        dx: f64,
        dy: f64,
    },
    Sleep {
        ms: u64,
    },
}

/// Optional trailing screenshot queued once an [`WmCommand::InputSequence`] settles.
#[derive(Debug)]
pub struct SequenceScreenshot {
    pub destination: crate::screenshot::Destination,
    pub grid_step: Option<u32>,
    /// When true, capture whichever window holds focus after settle (e.g., a
    /// newly opened file dialog) instead of the original target window.
    pub capture_focused: bool,
}

/// Which XKB layout group `wm-set-keyboard-layout!` should activate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardLayoutSpec {
    /// A zero-based index into the keymap's layout list.
    Index(usize),
    /// The group after the active one, wrapping around.
    Next,
    /// The group before the active one, wrapping around.
    Prev,
}

impl WmCommand {
    /// The variant's name without its payload, which can hold user text.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Place { .. } => "Place",
            Self::Focus { .. } => "Focus",
            Self::PresentFrame { .. } => "PresentFrame",
            Self::WithdrawFrame => "WithdrawFrame",
            Self::StopSharing => "StopSharing",
            Self::ClearFocus => "ClearFocus",
            Self::Close { .. } => "Close",
            Self::FocusRect { .. } => "FocusRect",
            Self::Message { .. } => "Message",
            Self::ClearMessage => "ClearMessage",
            Self::BorderColor { .. } => "BorderColor",
            Self::ConfigureAppearance(..) => "ConfigureAppearance",
            Self::RunAfter { .. } => "RunAfter",
            Self::Fullscreen { .. } => "Fullscreen",
            Self::Kill { .. } => "Kill",
            Self::WarpPointer { .. } => "WarpPointer",
            Self::Paste => "Paste",
            Self::SetClipboard { .. } => "SetClipboard",
            Self::SetPrimary { .. } => "SetPrimary",
            Self::PlaceFloat { .. } => "PlaceFloat",
            Self::Raise { .. } => "Raise",
            Self::SetFloating { .. } => "SetFloating",
            Self::SendString { .. } => "SendString",
            Self::Click { .. } => "Click",
            Self::ButtonPress { .. } => "ButtonPress",
            Self::ButtonRelease { .. } => "ButtonRelease",
            Self::Drag { .. } => "Drag",
            Self::SendKey { .. } => "SendKey",
            Self::PasteKey => "PasteKey",
            Self::Scroll { .. } => "Scroll",
            Self::Screenshot { .. } => "Screenshot",
            Self::InputSequence { .. } => "InputSequence",
            Self::Drop { .. } => "Drop",
            Self::WarpPointerRel { .. } => "WarpPointerRel",
            Self::SetKeyRepeat { .. } => "SetKeyRepeat",
            Self::SetKeyboardRepeat(..) => "SetKeyboardRepeat",
            Self::AddOverlay { .. } => "AddOverlay",
            Self::ClearOverlays => "ClearOverlays",
            Self::ReapplyInputConfig => "ReapplyInputConfig",
            Self::Spawn { .. } => "Spawn",
            Self::ChildExited { .. } => "ChildExited",
            Self::ConfigureOutput { .. } => "ConfigureOutput",
            Self::SetKeyboardLayout { .. } => "SetKeyboardLayout",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_command_name() {
        use std::{hint::black_box, time::Instant};

        // Exact pre-Wave 2A formatting path, including the early stop
        // before writing any of the variant's payload.
        fn legacy_name(command: &WmCommand) -> String {
            struct Name(String);
            impl std::fmt::Write for Name {
                fn write_str(&mut self, part: &str) -> std::fmt::Result {
                    let end = part
                        .find(|c: char| !c.is_ascii_alphanumeric())
                        .unwrap_or(part.len());
                    self.0.push_str(&part[..end]);
                    if end == part.len() {
                        Ok(())
                    } else {
                        Err(std::fmt::Error)
                    }
                }
            }
            let mut name = Name(String::new());
            let _ = std::fmt::write(&mut name, format_args!("{command:?}"));
            name.0
        }

        let commands = [
            WmCommand::Place {
                id: 1,
                x: 2,
                y: 3,
                w: 40,
                h: 50,
            },
            WmCommand::Focus { id: 2 },
            WmCommand::SendString {
                text: "private".to_owned(),
                delay_ms: 5,
            },
            WmCommand::ClearFocus,
        ];
        for command in &commands {
            assert_eq!(legacy_name(command), command.name());
        }
        let measure = |legacy: bool| {
            let count = 50_000;
            let start = Instant::now();
            let mut owned = 0;
            for _ in 0..count {
                for command in black_box(&commands) {
                    if legacy {
                        let name = black_box(legacy_name(command));
                        owned += usize::from(!name.is_empty());
                    } else {
                        black_box(command.name());
                    }
                }
            }
            (
                start.elapsed().as_nanos() as f64 / (count * commands.len()) as f64,
                owned,
            )
        };

        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..8 {
            for offset in 0..2 {
                let index = (round + offset) % 2;
                let (ns, owned) = measure(index == 0);
                assert_eq!(owned, if index == 0 { 200_000 } else { 0 });
                samples[index].push(ns);
            }
        }
        for list in &mut samples {
            list.sort_by(f64::total_cmp);
        }
        println!(
            "command name: {:.2} -> {:.2} ns/op, owned names per 200000 calls 200000 -> 0",
            (samples[0][3] + samples[0][4]) / 2.0,
            (samples[1][3] + samples[1][4]) / 2.0,
        );
    }

    #[test]
    fn name_omits_the_payload() {
        assert_eq!(WmCommand::ClearFocus.name(), "ClearFocus");
        let typed = WmCommand::SendString {
            text: "secret".into(),
            delay_ms: 0,
        };
        assert_eq!(typed.name(), "SendString");
        assert_eq!(WmCommand::Focus { id: 7 }.name(), "Focus");
    }
}
