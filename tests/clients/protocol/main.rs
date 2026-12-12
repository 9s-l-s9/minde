// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded raw Wayland clients for the private nested test compositor.
mod capture;
mod commits;
mod constraints;
mod emergency;
mod focus;
mod frames;
mod fullscreen;
mod idle;
mod input;
mod keyboard;
mod layer;
mod lock;
mod outputs;
mod popup;
#[path = "../../../src/portal.rs"]
mod portal;
mod render;
mod scene;
mod selection;
mod tearing;
mod typing;
mod virtual_pointer;
mod window;
mod wire;
mod xwayland;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("output-management") => outputs::management(&args[1..]),
        Some("output-power-lifecycle") => outputs::power_lifecycle(),
        Some("output-mode") => outputs::mode_limits(),
        Some("session-lock") => lock::run(),
        Some("lock-recovery") => lock::recovery_locker(),
        Some("emergency-exit") => lock::emergency_exit(),
        Some("emergency-config") => emergency::run(args.get(1).expect("locked or inhibited")),
        Some("input-lifecycle") => input::run(),
        Some("keyboard-filter") => keyboard::run(),
        Some("unicode-typing") => typing::run(),
        Some("pointer-constraints") => constraints::run(),
        Some("pointer-focus") => focus::run(),
        Some("x11-focus-restore") => focus::restore_x11(),
        Some("layer-unlock") => layer::unlock(),
        Some("layer-output") => layer::output_lifecycle(),
        Some("popup-placement") => popup::run(),
        Some("fractional-popups") => popup::fractional_scales(),
        Some("scene-layers") => scene::layers(),
        Some("scene-sharing") => capture::scene_sharing(),
        Some("scene-crop") => popup::capture_region(),
        Some("scene-message") => scene::message(),
        Some("scene-appearance") => scene::appearance(),
        Some("scene-cursor") => scene::cursor(),
        Some("virtual-pointer") => virtual_pointer::run(),
        Some("virtual-pointer-errors") => virtual_pointer::errors(),
        Some("portal-publish") => {
            let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
            assert_eq!(std::env::var("MINDE_PRIVATE_PORTAL_TEST").unwrap(), runtime);
            assert!(portal::publish(
                &std::env::var_os("WAYLAND_DISPLAY").unwrap()
            ));
        }
        Some("portal-pattern") => capture::portal_pattern(),
        Some("capture-window") => capture::windows(),
        Some("capture-clock") => capture::clock(),
        Some("capture-damage") => capture::damage::run(),
        Some("capture-lifecycle") => capture::run(&args[1..]),
        Some("winit-errors") => render::run(args.get(1).expect("render or swap")),
        Some("window-lifecycle") => window::run(),
        Some("frame-callbacks") => frames::run(),
        Some("surface-commits") => commits::run(),
        Some("idle-inhibit") => idle::run(&args[1..]),
        Some("idle-inhibitor-holder") => idle::holder(args.get(1).expect("ready path")),
        Some("window-fullscreen") => fullscreen::run(),
        Some("window-outputs") => window::outputs(),
        Some("xwayland-lifecycle") => xwayland::run(),
        Some("x11-metadata") => xwayland::metadata(),
        Some("x11-fullscreen") => xwayland::fullscreen_requests(),
        Some("selection-transfer") => selection::run(),
        Some("tearing-control") => tearing::run(),
        _ => panic!("select a protocol test scenario"),
    }
}
