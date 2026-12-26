//! Viewer input: GTK key/pointer events -> PC Set-1 scancodes and normalized coordinates.

use uulan_core::keymap::{KeyMap, ModKey, WIN, WIN_RIGHT};
use uulan_core::proto::{ScrollKind, OS_MAC};

/// GTK's Wayland keycode is the evdev key code + 8.
pub fn keycode_from_gtk(gdk_keycode: u32) -> Option<u16> {
    let evdev = gdk_keycode.checked_sub(8)?;
    if evdev == 0 || evdev > u16::MAX as u32 {
        return None;
    }
    evdev_to_scancode(evdev as u16)
}

/// Inverse of the host's `input::keycode` table: Linux evdev -> PC Set-1.
pub fn evdev_to_scancode(evdev: u16) -> Option<u16> {
    Some(match evdev {
        // Main block and F1-F12 share their numbering with Set-1.
        0x0001..=0x0058 => evdev,
        96 => 0xE01C,  // KP Enter
        97 => 0xE01D,  // Right Ctrl
        98 => 0xE035,  // KP /
        99 => 0xE037,  // Print Screen
        100 => 0xE038, // Right Alt
        102 => 0xE047, // Home
        103 => 0xE048, // Up
        104 => 0xE049, // Page Up
        105 => 0xE04B, // Left
        106 => 0xE04D, // Right
        107 => 0xE04F, // End
        108 => 0xE050, // Down
        109 => 0xE051, // Page Down
        110 => 0xE052, // Insert
        111 => 0xE053, // Delete
        113 => 0xE020, // Mute
        114 => 0xE02E, // Volume Down
        115 => 0xE030, // Volume Up
        119 => 0xE046, // Pause
        125 => 0xE05B, // Left Meta
        126 => 0xE05C, // Right Meta
        127 => 0xE05D, // Menu
        163 => 0xE019, // Next track
        164 => 0xE022, // Play/Pause
        165 => 0xE010, // Previous track
        166 => 0xE024, // Stop
        172 => 0xE032, // Browser Home
        _ => return None,
    })
}

/// Maps a pointer position in the picture widget (logical pixels) to the protocol's 0..65535
/// coordinates over the whole remote display, accounting for letterboxing (`ContentFit::Contain`).
pub fn pointer_norm(x: f64, y: f64, widget: (f64, f64), stream: (u32, u32)) -> (u16, u16) {
    let (ww, wh) = widget;
    let (sw, sh) = (stream.0 as f64, stream.1 as f64);
    if ww <= 0.0 || wh <= 0.0 || sw <= 0.0 || sh <= 0.0 {
        return (0, 0);
    }
    let scale = (ww / sw).min(wh / sh);
    let (cw, ch) = (sw * scale, sh * scale);
    let (ox, oy) = ((ww - cw) / 2.0, (wh - ch) / 2.0);
    let nx = ((x - ox) / cw).clamp(0.0, 1.0);
    let ny = ((y - oy) / ch).clamp(0.0, 1.0);
    ((nx * 65535.0).round() as u16, (ny * 65535.0).round() as u16)
}

/// On a Mac host the viewer's Ctrl maps to Command and Win maps to Control by the default
/// swapped key map. Super/Win is still expected to act as Command for system shortcuts
/// (Win+Tab -> Command+Tab), so it is sent past the swap when the map swaps it to Ctrl.
pub fn raw_super_to_command(host_os: u8, keys: KeyMap, sc: u16) -> bool {
    host_os == OS_MAC && keys.get(ModKey::Win) == ModKey::Ctrl && matches!(sc, WIN | WIN_RIGHT)
}

/// GTK smooth scroll deltas -> protocol scroll units (1/120 notch; dy > 0 scrolls up).
/// GTK reports positive dy for scrolling down, so the vertical axis is flipped. Whole-number
/// deltas from a mouse wheel stay `Wheel`; fractional trackpad deltas are `Fingers` and are
/// accumulated so the integer protocol field does not lose the remainder.
pub fn scroll_units(dx: f64, dy: f64, rem: &mut (f64, f64)) -> Option<(i16, i16, ScrollKind)> {
    let hx = dx * 120.0;
    let hy = -dy * 120.0;
    let is_notch = |v: f64| ((v / 120.0) - (v / 120.0).round()).abs() < 1e-3;
    if is_notch(hx) && is_notch(hy) && hx.abs() <= 1200.0 && hy.abs() <= 1200.0 {
        let (ix, iy) = (hx.round() as i32, hy.round() as i32);
        if ix == 0 && iy == 0 {
            return None;
        }
        return Some((
            ix.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            iy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            ScrollKind::Wheel,
        ));
    }
    let fx = rem.0 + hx;
    let fy = rem.1 + hy;
    let ix = fx.trunc() as i32;
    let iy = fy.trunc() as i32;
    rem.0 = fx - ix as f64;
    rem.1 = fy - iy as f64;
    if ix == 0 && iy == 0 {
        return None;
    }
    Some((
        ix.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        iy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        ScrollKind::Fingers,
    ))
}

/// GTK button number -> protocol button (0 left, 1 right, 2 middle, 3 back, 4 forward).
pub fn button_code(gdk_button: u32) -> Option<u8> {
    Some(match gdk_button {
        1 => 0,
        3 => 1,
        2 => 2,
        8 => 3,
        9 => 4,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_map_to_set1() {
        assert_eq!(keycode_from_gtk(38), Some(0x1E)); // A: evdev 30
        assert_eq!(keycode_from_gtk(37), Some(0x1D)); // Left Ctrl: evdev 29
        assert_eq!(keycode_from_gtk(50), Some(0x2A)); // Left Shift: evdev 42
        assert_eq!(keycode_from_gtk(113), Some(0xE04B)); // Left arrow: evdev 105
        assert_eq!(keycode_from_gtk(133), Some(0xE05B)); // Left Meta: evdev 125
        assert_eq!(keycode_from_gtk(7), None);
        assert_eq!(evdev_to_scancode(115), Some(0xE030)); // Volume up
    }

    #[test]
    fn pointer_maps_through_letterbox() {
        // 16:9 stream in a 1000x1000 widget: content is 1000x562.5 centred at y=218.75.
        let (x, y) = pointer_norm(500.0, 500.0, (1000.0, 1000.0), (1920, 1080));
        assert_eq!(x, 32768);
        assert!(y.abs_diff(32768) <= 1, "{y}");
        let (x, y) = pointer_norm(1000.0, 781.25, (1000.0, 1000.0), (1920, 1080));
        assert_eq!((x, y), (65535, 65535));
        let (x, y) = pointer_norm(-50.0, 10.0, (1000.0, 1000.0), (1920, 1080));
        assert_eq!((x, y), (0, 0));
    }

    #[test]
    fn scroll_flips_vertical() {
        let mut rem = (0.0, 0.0);
        assert_eq!(
            scroll_units(0.0, 1.0, &mut rem),
            Some((0, -120, ScrollKind::Wheel))
        );
        assert_eq!(
            scroll_units(0.0, -1.0, &mut rem),
            Some((0, 120, ScrollKind::Wheel))
        );
        assert_eq!(
            scroll_units(0.0, 0.25, &mut rem),
            Some((0, -30, ScrollKind::Fingers))
        );
        assert_eq!(
            scroll_units(0.0, 0.01, &mut rem),
            Some((0, -1, ScrollKind::Fingers))
        );
        assert_eq!(scroll_units(0.0, 0.001, &mut rem), None);
    }

    #[test]
    fn buttons_map() {
        assert_eq!(button_code(1), Some(0));
        assert_eq!(button_code(3), Some(1));
        assert_eq!(button_code(2), Some(2));
        assert_eq!(button_code(8), Some(3));
        assert_eq!(button_code(9), Some(4));
        assert_eq!(button_code(4), None);
    }

    #[test]
    fn mac_super_is_raw_command_under_default_map() {
        let swap = KeyMap::default();
        assert!(raw_super_to_command(OS_MAC, swap, WIN));
        assert!(raw_super_to_command(OS_MAC, swap, WIN_RIGHT));
        assert!(!raw_super_to_command(OS_MAC, swap, 0x1D));
        assert!(!raw_super_to_command(1, swap, WIN));
        assert!(!raw_super_to_command(OS_MAC, KeyMap::DIRECT, WIN));
    }
}
