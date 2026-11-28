// SPDX-License-Identifier: GPL-3.0-or-later

//! Unicode input through a temporary client keymap, without changing the
//! seat's XKB state, physical presses, layout groups or selections.

use smithay::{
    input::keyboard::{KeymapFile, SerializedMods, xkb},
    reexports::wayland_server::{
        Resource,
        protocol::wl_keyboard::{KeyState, KeymapFormat, WlKeyboard},
    },
    utils::SERIAL_COUNTER,
};
use std::{
    collections::VecDeque,
    io,
    os::fd::{AsFd, OwnedFd},
    sync::Arc,
};

/// Reserved code used only to reach KeyboardFocusTarget through Smithay's
/// forwarding path. The client receives a different, unpressed keycode.
pub(crate) const KEYCODE: u32 = 8;

type MapFd = (OwnedFd, u32);

#[derive(Debug)]
struct PreparedKeyboard {
    keyboard: WlKeyboard,
    temporary: MapFd,
    original: MapFd,
}

fn prepare_fd(map: &KeymapFile, sealed: bool) -> io::Result<MapFd> {
    let mut result = None;
    map.with_fd(sealed, |fd, size| {
        result = Some(fd.try_clone_to_owned().map(|fd| (fd, size as u32)));
    })?;
    result.expect("with_fd invoked its callback")
}

#[derive(Debug)]
pub(crate) struct UnicodeStroke {
    keyboards: Vec<PreparedKeyboard>,
    modifiers: SerializedMods,
    keycode: u32,
    deferred: bool,
}

/// Source text and restoration file for one seat keymap, plus recently
/// compiled temporary maps. Entries are immutable, so hits share them.
///
/// Staleness is excluded by identity: the cache owns a reference to the
/// `xkb::Keymap` it was built from, which libxkbcommon never mutates. While
/// that reference lives, its address cannot be recycled, so a different
/// `get_raw_ptr` always means a different keymap (layout switch, config
/// reload, virtual keyboard) and drops everything, with no mutation site
/// to remember. Returning to an earlier keymap object rebuilds as well.
///
/// A bare address, as `SyntheticKeymaps` keeps, could match a new keymap
/// allocated where a freed one was, and the client would then be restored
/// to the wrong map. Smithay asks that a keymap reference not outlive its
/// `Xkb` because libxkbcommon counts references without atomics. This one
/// is cloned and released only in `lookup`, which the compositor thread
/// calls with the seat's XKB lock held; the last release at shutdown has
/// no other thread to race.
#[derive(Default)]
pub(crate) struct UnicodeKeymapCache {
    keymap: Option<xkb::Keymap>,
    source: String,
    restoration: Option<Arc<KeymapFile>>,
    /// Least recently used first.
    entries: VecDeque<((u32, char), Arc<KeymapFile>)>,
    compiles: usize,
}

const CACHE_ENTRIES: usize = 16;

impl UnicodeKeymapCache {
    /// Returns the temporary map typing `ch` on `keycode` and the restoration
    /// map of `original`. The result never borrows from `original`.
    pub(crate) fn lookup(
        &mut self,
        original: &xkb::Keymap,
        keycode: u32,
        ch: char,
    ) -> Option<(Arc<KeymapFile>, Arc<KeymapFile>)> {
        if self
            .keymap
            .as_ref()
            .is_none_or(|known| known.get_raw_ptr() != original.get_raw_ptr())
        {
            self.entries.clear();
            self.source = original.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
            self.restoration = Some(Arc::new(KeymapFile::new(original)));
            self.keymap = Some(original.clone());
        }
        let restoration = Arc::clone(self.restoration.as_ref()?);
        let key = (keycode, ch);
        if let Some(index) = self.entries.iter().position(|(known, _)| *known == key) {
            let entry = self.entries.remove(index)?;
            let temporary = Arc::clone(&entry.1);
            self.entries.push_back(entry);
            return Some((temporary, restoration));
        }
        let name = original.key_get_name(xkb::Keycode::new(keycode))?;
        self.compiles += 1;
        let temporary = Arc::new(KeymapFile::new(&compile_temporary(&self.source, name, ch)?));
        if self.entries.len() == CACHE_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back((key, Arc::clone(&temporary)));
        Some((temporary, restoration))
    }
}

/// Splices a one-key override into the canonical `source` and compiles it.
fn compile_temporary(source: &str, name: &str, ch: char) -> Option<xkb::Keymap> {
    // libxkbcommon's canonical serialization ends with xkb_symbols and
    // then xkb_keymap. Add an override inside that final symbols section.
    // Keeping the full map also keeps X11's required compatibility table.
    let end = source.rfind("\n};\n\n};")?;
    let mut source = source.to_owned();
    source.insert_str(
        end,
        &format!(
            "\nreplace key <{name}> {{ type = \"ONE_LEVEL\", repeat = No,\n\
             symbols[Group1] = [ 0x{:x} ], actions[Group1] = [ NoAction() ] }};",
            xkb::utf32_to_keysym(ch as u32).raw()
        ),
    );
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_string(
        &context,
        source,
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
}

impl UnicodeStroke {
    pub(crate) fn new(
        ch: char,
        keycode: u32,
        original: &xkb::Keymap,
        cache: &mut UnicodeKeymapCache,
        modifiers: SerializedMods,
        keyboards: Vec<WlKeyboard>,
        deferred: bool,
    ) -> Option<Self> {
        let (temporary, original) = cache.lookup(original, keycode, ch)?;
        Self::prepare(temporary, original, modifiers, keyboards, keycode, deferred)
    }

    fn prepare(
        temporary: Arc<KeymapFile>,
        original: Arc<KeymapFile>,
        modifiers: SerializedMods,
        keyboards: Vec<WlKeyboard>,
        keycode: u32,
        deferred: bool,
    ) -> Option<Self> {
        // Prepare restoration descriptors before sending any event. Older
        // keyboards need writable copies; restoration must not depend on a
        // later successful temporary-file allocation.
        let keyboards = keyboards
            .into_iter()
            .map(|keyboard| {
                let sealed = keyboard.version() >= 7;
                Ok(PreparedKeyboard {
                    temporary: prepare_fd(&temporary, sealed)?,
                    original: prepare_fd(&original, sealed)?,
                    keyboard,
                })
            })
            .collect::<io::Result<Vec<_>>>()
            .ok()?;
        Some(Self {
            keyboards,
            modifiers,
            keycode,
            deferred,
        })
    }

    pub(crate) fn send(&self, time: u32) {
        let press = SERIAL_COUNTER.next_serial().into();
        let release = SERIAL_COUNTER.next_serial().into();
        for prepared in &self.keyboards {
            let keyboard = &prepared.keyboard;
            keyboard.keymap(
                KeymapFormat::XkbV1,
                prepared.temporary.0.as_fd(),
                prepared.temporary.1,
            );
            keyboard.modifiers(press, 0, 0, 0, 0);
            keyboard.key(press, time, self.keycode - 8, KeyState::Pressed);
            keyboard.key(release, time, self.keycode - 8, KeyState::Released);
            // Xwayland drains its queued key events on modifiers.
            keyboard.modifiers(release, 0, 0, 0, 0);
        }
        if !self.deferred {
            self.restore();
        }
    }

    pub(crate) fn restore(&self) {
        let serial = SERIAL_COUNTER.next_serial().into();
        let mods = self.modifiers;
        for prepared in &self.keyboards {
            let keyboard = &prepared.keyboard;
            keyboard.keymap(
                KeymapFormat::XkbV1,
                prepared.original.0.as_fd(),
                prepared.original.1,
            );
            keyboard.modifiers(
                serial,
                mods.depressed,
                mods.latched,
                mods.locked,
                mods.layout_effective,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn keymap(layout: &str) -> xkb::Keymap {
        xkb::Keymap::new_from_names(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            "",
            "",
            layout,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap()
    }

    /// KeymapFile keeps its text private; read it back through a plain copy.
    fn text(map: &KeymapFile) -> String {
        use std::os::unix::fs::FileExt;
        let mut text = String::new();
        map.with_fd(false, |fd, size| {
            let file = std::fs::File::from(fd.try_clone_to_owned().unwrap());
            let mut bytes = vec![0; size];
            file.read_exact_at(&mut bytes, 0).unwrap();
            text = String::from_utf8(bytes).unwrap();
        })
        .unwrap();
        text
    }

    /// The pre-cache path: serialize, splice, compile, wrap both maps.
    fn uncached(original: &xkb::Keymap, keycode: u32, ch: char) -> (KeymapFile, KeymapFile) {
        let name = original.key_get_name(xkb::Keycode::new(keycode)).unwrap();
        let source = original.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let temporary = compile_temporary(&source, name, ch).unwrap();
        (KeymapFile::new(&temporary), KeymapFile::new(original))
    }

    #[test]
    fn hit_shares_the_cached_files_without_compiling() {
        let map = keymap("us");
        let mut cache = UnicodeKeymapCache::default();
        let (first, restore) = cache.lookup(&map, 200, 'ä').unwrap();
        assert_eq!(cache.compiles, 1);
        let (second, again) = cache.lookup(&map, 200, 'ä').unwrap();
        assert_eq!(cache.compiles, 1);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&restore, &again));
    }

    #[test]
    fn char_keycode_and_keymap_each_miss() {
        let map = keymap("us");
        let mut cache = UnicodeKeymapCache::default();
        cache.lookup(&map, 200, 'ä').unwrap();
        cache.lookup(&map, 200, 'ö').unwrap();
        cache.lookup(&map, 201, 'ä').unwrap();
        assert_eq!(cache.compiles, 3);
        let other = keymap("de");
        cache.lookup(&other, 200, 'ä').unwrap();
        assert_eq!(cache.compiles, 4);
    }

    #[test]
    fn new_keymap_drops_entries_and_rebuilds_restoration() {
        let (first, second) = (keymap("us"), keymap("us"));
        let mut cache = UnicodeKeymapCache::default();
        let (temporary, restore) = cache.lookup(&first, 200, 'ä').unwrap();
        // Same text, different object: still a new generation.
        let (other_temporary, other_restore) = cache.lookup(&second, 200, 'ä').unwrap();
        assert_eq!(cache.compiles, 2);
        assert!(!Arc::ptr_eq(&temporary, &other_temporary));
        assert!(!Arc::ptr_eq(&restore, &other_restore));
        assert_eq!(cache.entries.len(), 1);
        // Going back must not resurrect the old entries.
        let (back, back_restore) = cache.lookup(&first, 200, 'ä').unwrap();
        assert_eq!(cache.compiles, 3);
        assert!(!Arc::ptr_eq(&temporary, &back));
        assert!(!Arc::ptr_eq(&restore, &back_restore));
    }

    #[test]
    fn least_recently_used_entry_is_evicted() {
        let map = keymap("us");
        let mut cache = UnicodeKeymapCache::default();
        let char_at = |index: u32| char::from_u32(0x100 + index).unwrap();
        for index in 0..16 {
            cache.lookup(&map, 200, char_at(index)).unwrap();
        }
        // Touch the oldest so the second oldest becomes the victim.
        cache.lookup(&map, 200, char_at(0)).unwrap();
        cache.lookup(&map, 200, char_at(16)).unwrap();
        assert_eq!(cache.compiles, 17);
        assert_eq!(cache.entries.len(), CACHE_ENTRIES);
        cache.lookup(&map, 200, char_at(0)).unwrap();
        assert_eq!(cache.compiles, 17, "touched entry survives");
        cache.lookup(&map, 200, char_at(1)).unwrap();
        assert_eq!(cache.compiles, 18, "least recently used entry was evicted");
    }

    #[test]
    fn cached_temporary_matches_the_uncached_map() {
        let map = keymap("us,de");
        let mut cache = UnicodeKeymapCache::default();
        let keycode = 200;
        let (temporary, restore) = cache.lookup(&map, keycode, 'ä').unwrap();
        let (expected, expected_restore) = uncached(&map, keycode, 'ä');
        assert_eq!(text(&temporary), text(&expected));
        assert_eq!(text(&restore), text(&expected_restore));
        assert_eq!(
            text(&restore),
            map.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
        );

        let compiled = xkb::Keymap::new_from_string(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            text(&temporary),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let symbols = |map: &xkb::Keymap, code: u32| {
            map.key_get_syms_by_level(xkb::Keycode::new(code), 0, 0)
                .to_vec()
        };
        assert_eq!(
            symbols(&compiled, keycode),
            [xkb::utf32_to_keysym('ä' as u32)]
        );
        for code in (9..=255).filter(|code| *code != keycode) {
            assert_eq!(symbols(&compiled, code), symbols(&map, code), "key {code}");
        }
    }

    #[test]
    #[ignore = "measurement only; run with --ignored --nocapture"]
    fn bench_unicode_keymap_cache() {
        const SAMPLES: usize = 60;
        let map = keymap("us");
        let mut cache = UnicodeKeymapCache::default();
        let stat = |name: &str, mut micros: Vec<f64>| {
            micros.sort_by(f64::total_cmp);
            println!(
                "{name:>9}: median {:8.1} us  p95 {:8.1} us",
                micros[micros.len() / 2],
                micros[micros.len() * 95 / 100]
            );
        };
        let (mut old, mut miss, mut hit) = (vec![], vec![], vec![]);
        cache.lookup(&map, 200, 'ä').unwrap();
        for index in 0..SAMPLES {
            let ch = char::from_u32(0x400 + index as u32).unwrap();
            let start = Instant::now();
            std::hint::black_box(uncached(&map, 200, ch));
            old.push(start.elapsed().as_secs_f64() * 1e6);
            let start = Instant::now();
            std::hint::black_box(cache.lookup(&map, 200, ch));
            miss.push(start.elapsed().as_secs_f64() * 1e6);
            let start = Instant::now();
            std::hint::black_box(cache.lookup(&map, 200, ch));
            hit.push(start.elapsed().as_secs_f64() * 1e6);
        }
        stat("uncached", old);
        stat("miss", miss);
        stat("hit", hit);
    }
}
