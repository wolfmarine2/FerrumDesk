//! Cross-platform key translation between Windows Virtual-Key codes (for FerrumTerm),
//! X11 KeySyms (for X11 XTest & XDG Portal), and Linux `evdev` keycodes (for Wayland
//! `zwp_virtual_keyboard`, XDG Portal keycode API, and `/dev/uinput`).

/// Canonical mapping entry tying Windows VK, X11 KeySym, and Linux evdev keycode together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyMapping {
    /// Windows Virtual-Key code (`VK_*`), 0 if no direct VK.
    pub win_vk: u16,
    /// X11 KeySym (unshifted base symbol).
    pub keysym: u32,
    /// Linux `input-event-codes.h` evdev keycode (`KEY_*`).
    pub evdev: u32,
}

/// Complete standard PC104/105 key table (Win32 VK <-> X11 KeySym <-> Linux evdev).
pub const KEY_TABLE: &[KeyMapping] = &[
    // Control & navigation
    KeyMapping {
        win_vk: 0x1B,
        keysym: 0xFF1B,
        evdev: 1,
    }, // Escape
    KeyMapping {
        win_vk: 0x08,
        keysym: 0xFF08,
        evdev: 14,
    }, // BackSpace
    KeyMapping {
        win_vk: 0x09,
        keysym: 0xFF09,
        evdev: 15,
    }, // Tab
    KeyMapping {
        win_vk: 0x0D,
        keysym: 0xFF0D,
        evdev: 28,
    }, // Return / Enter
    KeyMapping {
        win_vk: 0x20,
        keysym: 0x0020,
        evdev: 57,
    }, // Space
    KeyMapping {
        win_vk: 0x14,
        keysym: 0xFFE5,
        evdev: 58,
    }, // CapsLock
    KeyMapping {
        win_vk: 0x90,
        keysym: 0xFF7F,
        evdev: 69,
    }, // NumLock
    KeyMapping {
        win_vk: 0x91,
        keysym: 0xFF14,
        evdev: 70,
    }, // ScrollLock
    KeyMapping {
        win_vk: 0x2C,
        keysym: 0xFF61,
        evdev: 99,
    }, // PrintScreen / SysReq
    KeyMapping {
        win_vk: 0x13,
        keysym: 0xFF13,
        evdev: 119,
    }, // Pause
    KeyMapping {
        win_vk: 0x2D,
        keysym: 0xFF63,
        evdev: 110,
    }, // Insert
    KeyMapping {
        win_vk: 0x2E,
        keysym: 0xFFFF,
        evdev: 111,
    }, // Delete
    KeyMapping {
        win_vk: 0x24,
        keysym: 0xFF50,
        evdev: 102,
    }, // Home
    KeyMapping {
        win_vk: 0x23,
        keysym: 0xFF57,
        evdev: 107,
    }, // End
    KeyMapping {
        win_vk: 0x21,
        keysym: 0xFF55,
        evdev: 104,
    }, // PageUp
    KeyMapping {
        win_vk: 0x22,
        keysym: 0xFF56,
        evdev: 109,
    }, // PageDown
    KeyMapping {
        win_vk: 0x25,
        keysym: 0xFF51,
        evdev: 105,
    }, // Left
    KeyMapping {
        win_vk: 0x26,
        keysym: 0xFF52,
        evdev: 103,
    }, // Up
    KeyMapping {
        win_vk: 0x27,
        keysym: 0xFF53,
        evdev: 106,
    }, // Right
    KeyMapping {
        win_vk: 0x28,
        keysym: 0xFF54,
        evdev: 108,
    }, // Down
    KeyMapping {
        win_vk: 0x5D,
        keysym: 0xFF67,
        evdev: 127,
    }, // Menu / Compose
    // Modifiers
    KeyMapping {
        win_vk: 0xA0,
        keysym: 0xFFE1,
        evdev: 42,
    }, // Left Shift
    KeyMapping {
        win_vk: 0x10,
        keysym: 0xFFE1,
        evdev: 42,
    }, // Generic Shift -> Left Shift
    KeyMapping {
        win_vk: 0xA1,
        keysym: 0xFFE2,
        evdev: 54,
    }, // Right Shift
    KeyMapping {
        win_vk: 0xA2,
        keysym: 0xFFE3,
        evdev: 29,
    }, // Left Ctrl
    KeyMapping {
        win_vk: 0x11,
        keysym: 0xFFE3,
        evdev: 29,
    }, // Generic Ctrl -> Left Ctrl
    KeyMapping {
        win_vk: 0xA3,
        keysym: 0xFFE4,
        evdev: 97,
    }, // Right Ctrl
    KeyMapping {
        win_vk: 0xA4,
        keysym: 0xFFE9,
        evdev: 56,
    }, // Left Alt
    KeyMapping {
        win_vk: 0x12,
        keysym: 0xFFE9,
        evdev: 56,
    }, // Generic Alt -> Left Alt
    KeyMapping {
        win_vk: 0xA5,
        keysym: 0xFFEA,
        evdev: 100,
    }, // Right Alt / AltGr
    KeyMapping {
        win_vk: 0x5B,
        keysym: 0xFFEB,
        evdev: 125,
    }, // Left Super / Win
    KeyMapping {
        win_vk: 0x5C,
        keysym: 0xFFEC,
        evdev: 126,
    }, // Right Super / Win
    // Function keys F1-F12
    KeyMapping {
        win_vk: 0x70,
        keysym: 0xFFBE,
        evdev: 59,
    }, // F1
    KeyMapping {
        win_vk: 0x71,
        keysym: 0xFFBF,
        evdev: 60,
    }, // F2
    KeyMapping {
        win_vk: 0x72,
        keysym: 0xFFC0,
        evdev: 61,
    }, // F3
    KeyMapping {
        win_vk: 0x73,
        keysym: 0xFFC1,
        evdev: 62,
    }, // F4
    KeyMapping {
        win_vk: 0x74,
        keysym: 0xFFC2,
        evdev: 63,
    }, // F5
    KeyMapping {
        win_vk: 0x75,
        keysym: 0xFFC3,
        evdev: 64,
    }, // F6
    KeyMapping {
        win_vk: 0x76,
        keysym: 0xFFC4,
        evdev: 65,
    }, // F7
    KeyMapping {
        win_vk: 0x77,
        keysym: 0xFFC5,
        evdev: 66,
    }, // F8
    KeyMapping {
        win_vk: 0x78,
        keysym: 0xFFC6,
        evdev: 67,
    }, // F9
    KeyMapping {
        win_vk: 0x79,
        keysym: 0xFFC7,
        evdev: 68,
    }, // F10
    KeyMapping {
        win_vk: 0x7A,
        keysym: 0xFFC8,
        evdev: 87,
    }, // F11
    KeyMapping {
        win_vk: 0x7B,
        keysym: 0xFFC9,
        evdev: 88,
    }, // F12
    // Digits 0-9 (top row)
    KeyMapping {
        win_vk: 0x31,
        keysym: 0x0031,
        evdev: 2,
    }, // 1
    KeyMapping {
        win_vk: 0x32,
        keysym: 0x0032,
        evdev: 3,
    }, // 2
    KeyMapping {
        win_vk: 0x33,
        keysym: 0x0033,
        evdev: 4,
    }, // 3
    KeyMapping {
        win_vk: 0x34,
        keysym: 0x0034,
        evdev: 5,
    }, // 4
    KeyMapping {
        win_vk: 0x35,
        keysym: 0x0035,
        evdev: 6,
    }, // 5
    KeyMapping {
        win_vk: 0x36,
        keysym: 0x0036,
        evdev: 7,
    }, // 6
    KeyMapping {
        win_vk: 0x37,
        keysym: 0x0037,
        evdev: 8,
    }, // 7
    KeyMapping {
        win_vk: 0x38,
        keysym: 0x0038,
        evdev: 9,
    }, // 8
    KeyMapping {
        win_vk: 0x39,
        keysym: 0x0039,
        evdev: 10,
    }, // 9
    KeyMapping {
        win_vk: 0x30,
        keysym: 0x0030,
        evdev: 11,
    }, // 0
    // Punctuation (US QWERTY physical positions)
    KeyMapping {
        win_vk: 0xBD,
        keysym: 0x002D,
        evdev: 12,
    }, // -
    KeyMapping {
        win_vk: 0xBB,
        keysym: 0x003D,
        evdev: 13,
    }, // =
    KeyMapping {
        win_vk: 0xDB,
        keysym: 0x005B,
        evdev: 26,
    }, // [
    KeyMapping {
        win_vk: 0xDD,
        keysym: 0x005D,
        evdev: 27,
    }, // ]
    KeyMapping {
        win_vk: 0xBA,
        keysym: 0x003B,
        evdev: 39,
    }, // ;
    KeyMapping {
        win_vk: 0xDE,
        keysym: 0x0027,
        evdev: 40,
    }, // '
    KeyMapping {
        win_vk: 0xC0,
        keysym: 0x0060,
        evdev: 41,
    }, // `
    KeyMapping {
        win_vk: 0xDC,
        keysym: 0x005C,
        evdev: 43,
    }, // \
    KeyMapping {
        win_vk: 0xBC,
        keysym: 0x002C,
        evdev: 51,
    }, // ,
    KeyMapping {
        win_vk: 0xBE,
        keysym: 0x002E,
        evdev: 52,
    }, // .
    KeyMapping {
        win_vk: 0xBF,
        keysym: 0x002F,
        evdev: 53,
    }, // /
    // Letters A-Z (mapped to lowercase X11 keysyms)
    KeyMapping {
        win_vk: 0x51,
        keysym: b'q' as u32,
        evdev: 16,
    },
    KeyMapping {
        win_vk: 0x57,
        keysym: b'w' as u32,
        evdev: 17,
    },
    KeyMapping {
        win_vk: 0x45,
        keysym: b'e' as u32,
        evdev: 18,
    },
    KeyMapping {
        win_vk: 0x52,
        keysym: b'r' as u32,
        evdev: 19,
    },
    KeyMapping {
        win_vk: 0x54,
        keysym: b't' as u32,
        evdev: 20,
    },
    KeyMapping {
        win_vk: 0x59,
        keysym: b'y' as u32,
        evdev: 21,
    },
    KeyMapping {
        win_vk: 0x55,
        keysym: b'u' as u32,
        evdev: 22,
    },
    KeyMapping {
        win_vk: 0x49,
        keysym: b'i' as u32,
        evdev: 23,
    },
    KeyMapping {
        win_vk: 0x4F,
        keysym: b'o' as u32,
        evdev: 24,
    },
    KeyMapping {
        win_vk: 0x50,
        keysym: b'p' as u32,
        evdev: 25,
    },
    KeyMapping {
        win_vk: 0x41,
        keysym: b'a' as u32,
        evdev: 30,
    },
    KeyMapping {
        win_vk: 0x53,
        keysym: b's' as u32,
        evdev: 31,
    },
    KeyMapping {
        win_vk: 0x44,
        keysym: b'd' as u32,
        evdev: 32,
    },
    KeyMapping {
        win_vk: 0x46,
        keysym: b'f' as u32,
        evdev: 33,
    },
    KeyMapping {
        win_vk: 0x47,
        keysym: b'g' as u32,
        evdev: 34,
    },
    KeyMapping {
        win_vk: 0x48,
        keysym: b'h' as u32,
        evdev: 35,
    },
    KeyMapping {
        win_vk: 0x4A,
        keysym: b'j' as u32,
        evdev: 36,
    },
    KeyMapping {
        win_vk: 0x4B,
        keysym: b'k' as u32,
        evdev: 37,
    },
    KeyMapping {
        win_vk: 0x4C,
        keysym: b'l' as u32,
        evdev: 38,
    },
    KeyMapping {
        win_vk: 0x5A,
        keysym: b'z' as u32,
        evdev: 44,
    },
    KeyMapping {
        win_vk: 0x58,
        keysym: b'x' as u32,
        evdev: 45,
    },
    KeyMapping {
        win_vk: 0x43,
        keysym: b'c' as u32,
        evdev: 46,
    },
    KeyMapping {
        win_vk: 0x56,
        keysym: b'v' as u32,
        evdev: 47,
    },
    KeyMapping {
        win_vk: 0x42,
        keysym: b'b' as u32,
        evdev: 48,
    },
    KeyMapping {
        win_vk: 0x4E,
        keysym: b'n' as u32,
        evdev: 49,
    },
    KeyMapping {
        win_vk: 0x4D,
        keysym: b'm' as u32,
        evdev: 50,
    },
    // Numpad
    KeyMapping {
        win_vk: 0x60,
        keysym: 0xFFB0,
        evdev: 82,
    }, // KP_0
    KeyMapping {
        win_vk: 0x61,
        keysym: 0xFFB1,
        evdev: 79,
    }, // KP_1
    KeyMapping {
        win_vk: 0x62,
        keysym: 0xFFB2,
        evdev: 80,
    }, // KP_2
    KeyMapping {
        win_vk: 0x63,
        keysym: 0xFFB3,
        evdev: 81,
    }, // KP_3
    KeyMapping {
        win_vk: 0x64,
        keysym: 0xFFB4,
        evdev: 75,
    }, // KP_4
    KeyMapping {
        win_vk: 0x65,
        keysym: 0xFFB5,
        evdev: 76,
    }, // KP_5
    KeyMapping {
        win_vk: 0x66,
        keysym: 0xFFB6,
        evdev: 77,
    }, // KP_6
    KeyMapping {
        win_vk: 0x67,
        keysym: 0xFFB7,
        evdev: 71,
    }, // KP_7
    KeyMapping {
        win_vk: 0x68,
        keysym: 0xFFB8,
        evdev: 72,
    }, // KP_8
    KeyMapping {
        win_vk: 0x69,
        keysym: 0xFFB9,
        evdev: 73,
    }, // KP_9
    KeyMapping {
        win_vk: 0x6A,
        keysym: 0xFFAA,
        evdev: 55,
    }, // KP_Multiply
    KeyMapping {
        win_vk: 0x6B,
        keysym: 0xFFAB,
        evdev: 78,
    }, // KP_Add
    KeyMapping {
        win_vk: 0x6D,
        keysym: 0xFFAD,
        evdev: 74,
    }, // KP_Subtract
    KeyMapping {
        win_vk: 0x6E,
        keysym: 0xFFAE,
        evdev: 83,
    }, // KP_Decimal
    KeyMapping {
        win_vk: 0x6F,
        keysym: 0xFFAF,
        evdev: 98,
    }, // KP_Divide
];

/// Translate a Windows Virtual-Key code (`VK_*`) into `(X11 KeySym, Linux evdev keycode)`.
pub fn from_windows_vk(win_vk: u16, shifted: bool) -> Option<(u32, u32)> {
    let entry = KEY_TABLE.iter().find(|k| k.win_vk == win_vk)?;
    let keysym = if shifted && (0x61..=0x7A).contains(&entry.keysym) {
        entry.keysym - 0x20
    } else {
        entry.keysym
    };
    Some((keysym, entry.evdev))
}

/// Translate an X11 KeySym into a Linux `evdev` keycode (normalizing uppercase ASCII).
pub fn keysym_to_evdev(keysym: u32) -> Option<u32> {
    let normalized = if (b'A' as u32..=b'Z' as u32).contains(&keysym) {
        keysym + 0x20
    } else {
        match keysym {
            // Common shifted US symbols mapped back to physical base key
            0x0021 => b'1' as u32, // !
            0x0040 => b'2' as u32, // @
            0x0023 => b'3' as u32, // #
            0x0024 => b'4' as u32, // $
            0x0025 => b'5' as u32, // %
            0x005E => b'6' as u32, // ^
            0x0026 => b'7' as u32, // &
            0x002A => b'8' as u32, // *
            0x0028 => b'9' as u32, // (
            0x0029 => b'0' as u32, // )
            0x005F => b'-' as u32, // _
            0x002B => b'=' as u32, // +
            0x007B => b'[' as u32, // {
            0x007D => b']' as u32, // }
            0x007C => b'\\' as u32,
            0x003A => b';' as u32, // :
            0x0022 => b'\'' as u32,
            0x007E => b'`' as u32, // ~
            0x003C => b',' as u32, // <
            0x003E => b'.' as u32, // >
            0x003F => b'/' as u32, // ?
            _ => keysym,
        }
    };
    KEY_TABLE
        .iter()
        .find(|k| k.keysym == normalized)
        .map(|k| k.evdev)
}

/// Translate a Linux `evdev` keycode into an unshifted X11 KeySym.
pub fn evdev_to_keysym(evdev: u32) -> Option<u32> {
    KEY_TABLE
        .iter()
        .find(|k| k.evdev == evdev)
        .map(|k| k.keysym)
}

/// Convert any Unicode scalar value to an X11 KeySym (Latin-1 directly or `0x0100_0000 | cp`).
pub fn char_to_keysym(ch: char) -> u32 {
    match ch {
        '\n' | '\r' => 0xFF0D,
        '\t' => 0xFF09,
        '\x08' => 0xFF08,
        '\x1b' => 0xFF1B,
        c if (c as u32) >= 0x20 && (c as u32) <= 0xFF => c as u32,
        c => 0x0100_0000 | (c as u32),
    }
}

/// Return true if typing this ASCII character on a standard US layout requires holding Shift.
pub fn keysym_needs_shift(keysym: u32) -> bool {
    (b'A' as u32..=b'Z' as u32).contains(&keysym)
        || matches!(
            keysym,
            0x21 | 0x40
                | 0x23
                | 0x24
                | 0x25
                | 0x5E
                | 0x26
                | 0x2A
                | 0x28
                | 0x29
                | 0x5F
                | 0x2B
                | 0x7B
                | 0x7D
                | 0x7C
                | 0x3A
                | 0x22
                | 0x7E
                | 0x3C
                | 0x3E
                | 0x3F
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_vk_x11_evdev_roundtrip() {
        assert_eq!(from_windows_vk(0x41, false), Some((b'a' as u32, 30)));
        assert_eq!(from_windows_vk(0x41, true), Some((b'A' as u32, 30)));
        assert_eq!(keysym_to_evdev(b'A' as u32), Some(30));
        assert_eq!(evdev_to_keysym(28), Some(0xFF0D));
        assert_eq!(char_to_keysym('中'), 0x0100_0000 | ('中' as u32));
        assert!(keysym_needs_shift(b'!' as u32));
        assert!(!keysym_needs_shift(b'1' as u32));
    }
}
