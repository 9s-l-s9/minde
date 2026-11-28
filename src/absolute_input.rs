// SPDX-License-Identifier: MIT
//! Physical absolute-device output associations and coordinate mapping.
use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{Hash, Hasher},
};

use smithay::{
    desktop::{Space, Window},
    output::{Output, WeakOutput},
    utils::{Logical, Point, Rectangle},
};

use crate::{guile::InputRule, state::clamp_point_to_rectangles};

struct Mapping {
    configured: Option<String>,
    associated: Option<String>,
    /// Output chosen for topology generation `.0`. Geometry and transform
    /// are always read fresh; only the name-based priority walk is cached.
    /// Rebuilt with the mapping, so device config changes reset it. Weak, so
    /// an idle device never keeps a removed output alive.
    selected: RefCell<Option<(u64, WeakOutput)>>,
}

#[derive(Default)]
pub(crate) struct AbsoluteInputMappings {
    devices: HashMap<String, Mapping>,
    topology: RefCell<Topology>,
    /// Priority walks performed (name scans), for tests and benchmarks.
    #[cfg(test)]
    scans: std::cell::Cell<u64>,
}

/// One mapped output as last seen.
struct Seen {
    address: usize,
    /// Pins the allocation, so `address` cannot be reused by a later output.
    _pin: WeakOutput,
    /// Whether it had a mode; only those are selectable targets.
    eligible: bool,
}

/// The mapped outputs last seen, in space order. Names are immutable per
/// Output, so identity and eligibility are everything the priority walk
/// depends on besides the mapping.
#[derive(Default)]
struct Topology {
    outputs: Vec<Seen>,
    generation: u64,
}

/// Address of the output's shared state, read through its identity `Hash`
/// (Smithay hashes exactly that pointer). Equal addresses of two live or
/// pinned outputs mean the same output.
fn address(output: &Output) -> usize {
    struct Address(usize);
    impl Hasher for Address {
        fn finish(&self) -> u64 {
            self.0 as u64
        }
        fn write(&mut self, bytes: &[u8]) {
            for byte in bytes {
                self.0 = self.0.rotate_left(8) ^ usize::from(*byte);
            }
        }
        fn write_usize(&mut self, value: usize) {
            self.0 = value;
        }
    }
    let mut hasher = Address(0);
    output.hash(&mut hasher);
    hasher.0
}

impl Topology {
    /// Generation of the current output set; allocation-free while it is
    /// unchanged. Any add, remove, reorder or replacement starts a new
    /// generation, as does an output gaining its first mode.
    ///
    /// The per-event check (`exact == false`) takes no lock for outputs
    /// already known to have a mode. One of them losing its mode cannot
    /// change another output's selection; the device that selected it
    /// notices the missing geometry and rescans with `exact`, which
    /// compares every output's state.
    fn observe(&mut self, space: &Space<Window>, exact: bool) -> u64 {
        let mut current = space.outputs();
        let unchanged = self.outputs.iter().all(|seen| {
            current.next().is_some_and(|output| {
                seen.address == address(output)
                    && ((seen.eligible && !exact)
                        || seen.eligible == output.current_mode().is_some())
            })
        }) && current.next().is_none();
        if !unchanged {
            self.outputs.clear();
            self.outputs.extend(space.outputs().map(|output| Seen {
                address: address(output),
                _pin: output.downgrade(),
                eligible: output.current_mode().is_some(),
            }));
            self.generation += 1;
        }
        self.generation
    }
}

impl AbsoluteInputMappings {
    /// Cache metadata and matching rules when a libinput device arrives or
    /// configuration changes, rather than querying libinput on every motion.
    pub(crate) fn configure(
        &mut self,
        id: String,
        name: &str,
        associated: Option<String>,
        rules: &[InputRule],
    ) {
        let configured = rules
            .iter()
            .filter(|rule| name.contains(&rule.match_name))
            .filter_map(|rule| rule.map_to_output.as_ref())
            .next_back()
            .filter(|name| !name.is_empty())
            .cloned();
        self.devices.insert(
            id,
            Mapping {
                configured,
                associated,
                selected: RefCell::new(None),
            },
        );
    }

    pub(crate) fn remove(&mut self, id: &str) {
        self.devices.remove(id);
    }

    pub(crate) fn position(
        &self,
        space: &Space<Window>,
        id: &str,
        normalized: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        if !normalized.x.is_finite() || !normalized.y.is_finite() {
            return None;
        }
        let mapping = self.devices.get(id);
        let (output, geometry) = if let Some(mapping) = mapping {
            self.target(space, mapping)?
        } else {
            // Winit supplies window-relative coordinates. Its output's
            // Flipped180 is a framebuffer convention, not a physical panel
            // orientation, and must not flip host pointer/touch input.
            space
                .outputs()
                .find_map(|output| Some((output.clone(), space.output_geometry(output)?)))?
        };
        if mapping.is_none() {
            // Keep unbounded host samples for relative deltas under a lock.
            // pointer_absolute_motion clamps the visible cursor separately.
            return Some(
                geometry.loc.to_f64()
                    + Point::from((
                        normalized.x * geometry.size.w as f64,
                        normalized.y * geometry.size.h as f64,
                    )),
            );
        }
        let transform = output.current_transform();
        let normalized: Point<f64, Logical> = transform.transform_point_in(
            (normalized.x.clamp(0.0, 1.0), normalized.y.clamp(0.0, 1.0)).into(),
            &(1.0, 1.0).into(),
        );
        let position = geometry.loc.to_f64()
            + Point::from((
                normalized.x * geometry.size.w as f64,
                normalized.y * geometry.size.h as f64,
            ));
        Some(clamp_point_to_rectangles(position, [geometry]))
    }

    /// The mapped device's output and its current geometry, from the cached
    /// selection while the topology generation matches and the output still
    /// has geometry, otherwise from a fresh priority walk.
    fn target(
        &self,
        space: &Space<Window>,
        mapping: &Mapping,
    ) -> Option<(Output, Rectangle<i32, Logical>)> {
        let generation = self.topology.borrow_mut().observe(space, false);
        let cached = mapping
            .selected
            .borrow()
            .as_ref()
            .filter(|(seen, _)| *seen == generation)
            .and_then(|(_, output)| output.upgrade());
        if let Some(output) = cached
            && let Some(geometry) = space.output_geometry(&output)
        {
            return Some((output, geometry));
        }
        #[cfg(test)]
        self.scans.set(self.scans.get() + 1);
        let generation = self.topology.borrow_mut().observe(space, true);
        let output = select_output(space, mapping)?;
        let geometry = space.output_geometry(&output)?;
        *mapping.selected.borrow_mut() = Some((generation, output.downgrade()));
        Some((output, geometry))
    }
}

/// Priority: configured, associated, lexicographic internal panel,
/// lexicographic enabled output.
fn select_output(space: &Space<Window>, mapping: &Mapping) -> Option<Output> {
    let named = |name: &String| {
        space
            .outputs()
            .find(|output| output.name() == *name && space.output_geometry(output).is_some())
    };
    mapping
        .configured
        .as_ref()
        .and_then(named)
        .or_else(|| mapping.associated.as_ref().and_then(named))
        .or_else(|| {
            space
                .outputs()
                .filter(|output| {
                    internal_panel(&output.name()) && space.output_geometry(output).is_some()
                })
                .min_by_key(|output| output.name())
        })
        .or_else(|| {
            space
                .outputs()
                .filter(|output| space.output_geometry(output).is_some())
                .min_by_key(|output| output.name())
        })
        .cloned()
}

fn internal_panel(name: &str) -> bool {
    ["eDP-", "LVDS-", "DSI-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests;
