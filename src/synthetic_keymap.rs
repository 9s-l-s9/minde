// SPDX-License-Identifier: MIT

use std::collections::HashMap;

use smithay::input::keyboard::xkb::{self, Keycode, Keymap, Keysym};

pub(crate) enum Lookup {
    Shortcuts,
    Text,
}

#[derive(Default)]
pub(crate) struct SyntheticKeymaps {
    keymap: usize,
    layouts: HashMap<u32, SyntheticLayout>,
}

impl SyntheticKeymaps {
    pub(crate) fn prepare(&mut self, keymap: &Keymap, layout: u32, lookup: &Lookup) {
        // The seat owns the keymap. Cache its identity without retaining an
        // XKB handle beyond the lifetime of the context that protects it.
        let identity = keymap.get_raw_ptr() as usize;
        if self.keymap != identity {
            self.layouts.clear();
            self.keymap = identity;
        }
        let cached = self.layouts.entry(layout).or_default();
        match lookup {
            Lookup::Shortcuts => {
                cached
                    .shortcuts
                    .get_or_insert_with(|| shortcut_map(keymap, layout));
            }
            Lookup::Text => {
                cached.text.get_or_insert_with(|| text_map(keymap, layout));
            }
        }
    }

    pub(crate) fn layout(&self, index: u32) -> &SyntheticLayout {
        &self.layouts[&index]
    }
}

#[derive(Default)]
pub(crate) struct SyntheticLayout {
    shortcuts: Option<HashMap<Keysym, (Keycode, bool)>>,
    text: Option<HashMap<char, (Keycode, ModifierKeys)>>,
}

impl SyntheticLayout {
    pub(crate) fn shortcut(&self, sym: Keysym) -> Option<(Keycode, bool)> {
        self.shortcuts.as_ref()?.get(&sym).copied()
    }

    pub(crate) fn modifier(&self, sym: u32) -> Option<Keycode> {
        self.shortcut(Keysym::new(sym))
            .filter(|&(_, shifted)| !shifted)
            .map(|(code, _)| code)
    }

    pub(crate) fn character(&self, ch: char) -> Option<(Keycode, &[Keycode])> {
        let (code, modifiers) = self.text.as_ref()?.get(&ch)?;
        Some((*code, &modifiers.codes[..modifiers.len]))
    }
}

fn shortcut_map(keymap: &Keymap, layout: u32) -> HashMap<Keysym, (Keycode, bool)> {
    let mut shortcuts = HashMap::new();
    for raw in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        let code = Keycode::new(raw);
        for level in 0..2 {
            let shifted = level == 1;
            for &symbol in keymap.key_get_syms_by_level(code, layout, level) {
                let stored = shortcuts.entry(symbol).or_insert((code, shifted));
                if stored.1 && !shifted {
                    *stored = (code, shifted);
                }
            }
        }
    }
    shortcuts
}

#[derive(Clone, Copy)]
struct ModifierKeys {
    codes: [Keycode; 5],
    len: usize,
}

fn modifier_keys(keymap: &Keymap, layout: u32) -> [Option<Keycode>; u32::BITS as usize] {
    let mut keys = [None; u32::BITS as usize];
    for raw in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        let code = Keycode::new(raw);
        for sym in keymap.key_get_syms_by_level(code, layout, 0) {
            let name = match sym.raw() {
                xkb::keysyms::KEY_Shift_L => xkb::MOD_NAME_SHIFT,
                xkb::keysyms::KEY_Control_L => xkb::MOD_NAME_CTRL,
                xkb::keysyms::KEY_Alt_L => xkb::MOD_NAME_ALT,
                xkb::keysyms::KEY_Super_L => xkb::MOD_NAME_LOGO,
                xkb::keysyms::KEY_ISO_Level3_Shift => xkb::MOD_NAME_ISO_LEVEL3_SHIFT,
                _ => continue,
            };
            if let Some(key) = keys.get_mut(keymap.mod_get_index(name) as usize) {
                key.get_or_insert(code);
            }
        }
    }
    keys
}

fn text_map(keymap: &Keymap, layout: u32) -> HashMap<char, (Keycode, ModifierKeys)> {
    let available = modifier_keys(keymap, layout);
    let modifiers_for = |mut mask: xkb::ModMask| {
        // Only the five modifiers in modifier_keys can be represented.
        let mut keys = ModifierKeys {
            codes: [Keycode::new(0); 5],
            len: 0,
        };
        while mask != 0 {
            let index = mask.trailing_zeros();
            keys.codes[keys.len] = available[index as usize]?;
            keys.len += 1;
            mask &= !(1 << index);
        }
        Some(keys)
    };
    let mut text: HashMap<char, (Keycode, ModifierKeys)> = HashMap::new();

    for raw in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        let code = Keycode::new(raw);
        for level in 0..keymap.num_levels_for_key(code, layout) {
            let mut masks = [xkb::ModMask::default(); 16];
            let count = keymap.key_get_mods_for_level(code, layout, level, &mut masks);
            let Some(modifiers) = masks[..count]
                .iter()
                .copied()
                .filter_map(modifiers_for)
                .min_by_key(|keys| keys.len)
            else {
                continue;
            };
            for &symbol in keymap.key_get_syms_by_level(code, layout, level) {
                let unicode = xkb::keysym_to_utf32(symbol);
                if unicode != 0
                    && let Some(ch) = char::from_u32(unicode)
                    && text.get(&ch).is_none_or(|(_, old)| modifiers.len < old.len)
                {
                    text.insert(ch, (code, modifiers));
                }
            }
        }
    }
    text
}
