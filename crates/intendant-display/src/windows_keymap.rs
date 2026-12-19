//! Map DOM `KeyboardEvent.code` to Win32 Virtual-Key codes (`VK_*`).
//!
//! Phase 1: physical key semantics only -- this maps physical key positions,
//! not character output. Non-US layouts will produce incorrect characters for
//! text entry. This mirrors the evdev keymap in `keymap.rs` and the CGKeyCode
//! keymap in `macos_keymap.rs`, but targets Win32 virtual-key codes from
//! `<winuser.h>` (the `VK_*` constants).
//!
//! Virtual-key codes are what `SendInput` consumes when `KEYEVENTF_SCANCODE`
//! is **not** set: the `ki.wVk` field carries the VK and Windows derives the
//! scan code via `MapVirtualKey`. The injection side ([`super::windows`]) sets
//! `KEYEVENTF_EXTENDEDKEY` for the keys that live in the extended block of the
//! keyboard (arrows, navigation cluster, right-hand modifiers, numpad
//! divide/enter) so that, e.g., the right Ctrl is distinguishable from the
//! left and the arrow keys are not confused with the numpad. The set of
//! extended keys is reported by [`is_extended_key`].

/// Returns the Win32 virtual-key code for the given DOM `KeyboardEvent.code`
/// value, or `None` if the code is unrecognised.
///
/// Values are the numeric `VK_*` constants from `<winuser.h>`. Letters and
/// digits map to their ASCII values (`'A'`..=`'Z'`, `'0'`..=`'9'`), which is
/// the documented Win32 convention -- there are no dedicated `VK_A` macros.
pub fn dom_code_to_vk(code: &str) -> Option<u16> {
    Some(match code {
        // Row 0 -- Escape + Function keys
        "Escape" => 0x1B, // VK_ESCAPE
        "F1" => 0x70,     // VK_F1
        "F2" => 0x71,     // VK_F2
        "F3" => 0x72,     // VK_F3
        "F4" => 0x73,     // VK_F4
        "F5" => 0x74,     // VK_F5
        "F6" => 0x75,     // VK_F6
        "F7" => 0x76,     // VK_F7
        "F8" => 0x77,     // VK_F8
        "F9" => 0x78,     // VK_F9
        "F10" => 0x79,    // VK_F10
        "F11" => 0x7A,    // VK_F11
        "F12" => 0x7B,    // VK_F12

        // Row 1 -- Digits and top-row punctuation
        "Backquote" => 0xC0, // VK_OEM_3
        "Digit1" => 0x31,    // '1'
        "Digit2" => 0x32,    // '2'
        "Digit3" => 0x33,    // '3'
        "Digit4" => 0x34,    // '4'
        "Digit5" => 0x35,    // '5'
        "Digit6" => 0x36,    // '6'
        "Digit7" => 0x37,    // '7'
        "Digit8" => 0x38,    // '8'
        "Digit9" => 0x39,    // '9'
        "Digit0" => 0x30,    // '0'
        "Minus" => 0xBD,     // VK_OEM_MINUS
        "Equal" => 0xBB,     // VK_OEM_PLUS
        "Backspace" => 0x08, // VK_BACK

        // Row 2 -- QWERTY
        "Tab" => 0x09,          // VK_TAB
        "KeyQ" => 0x51,         // 'Q'
        "KeyW" => 0x57,         // 'W'
        "KeyE" => 0x45,         // 'E'
        "KeyR" => 0x52,         // 'R'
        "KeyT" => 0x54,         // 'T'
        "KeyY" => 0x59,         // 'Y'
        "KeyU" => 0x55,         // 'U'
        "KeyI" => 0x49,         // 'I'
        "KeyO" => 0x4F,         // 'O'
        "KeyP" => 0x50,         // 'P'
        "BracketLeft" => 0xDB,  // VK_OEM_4
        "BracketRight" => 0xDD, // VK_OEM_6
        "Backslash" => 0xDC,    // VK_OEM_5

        // Row 3 -- ASDF
        "CapsLock" => 0x14,  // VK_CAPITAL
        "KeyA" => 0x41,      // 'A'
        "KeyS" => 0x53,      // 'S'
        "KeyD" => 0x44,      // 'D'
        "KeyF" => 0x46,      // 'F'
        "KeyG" => 0x47,      // 'G'
        "KeyH" => 0x48,      // 'H'
        "KeyJ" => 0x4A,      // 'J'
        "KeyK" => 0x4B,      // 'K'
        "KeyL" => 0x4C,      // 'L'
        "Semicolon" => 0xBA, // VK_OEM_1
        "Quote" => 0xDE,     // VK_OEM_7
        "Enter" => 0x0D,     // VK_RETURN

        // Row 4 -- ZXCV
        "ShiftLeft" => 0xA0,  // VK_LSHIFT
        "KeyZ" => 0x5A,       // 'Z'
        "KeyX" => 0x58,       // 'X'
        "KeyC" => 0x43,       // 'C'
        "KeyV" => 0x56,       // 'V'
        "KeyB" => 0x42,       // 'B'
        "KeyN" => 0x4E,       // 'N'
        "KeyM" => 0x4D,       // 'M'
        "Comma" => 0xBC,      // VK_OEM_COMMA
        "Period" => 0xBE,     // VK_OEM_PERIOD
        "Slash" => 0xBF,      // VK_OEM_2
        "ShiftRight" => 0xA1, // VK_RSHIFT

        // Row 5 -- Bottom (modifiers + space)
        "ControlLeft" => 0xA2,  // VK_LCONTROL
        "MetaLeft" => 0x5B,     // VK_LWIN
        "AltLeft" => 0xA4,      // VK_LMENU
        "Space" => 0x20,        // VK_SPACE
        "AltRight" => 0xA5,     // VK_RMENU
        "MetaRight" => 0x5C,    // VK_RWIN
        "ContextMenu" => 0x5D,  // VK_APPS (the "menu" key)
        "ControlRight" => 0xA3, // VK_RCONTROL

        // Navigation cluster
        "PrintScreen" => 0x2C, // VK_SNAPSHOT
        "ScrollLock" => 0x91,  // VK_SCROLL
        "Pause" => 0x13,       // VK_PAUSE
        "Insert" => 0x2D,      // VK_INSERT
        "Home" => 0x24,        // VK_HOME
        "PageUp" => 0x21,      // VK_PRIOR
        "Delete" => 0x2E,      // VK_DELETE
        "End" => 0x23,         // VK_END
        "PageDown" => 0x22,    // VK_NEXT

        // Arrow keys
        "ArrowUp" => 0x26,    // VK_UP
        "ArrowLeft" => 0x25,  // VK_LEFT
        "ArrowDown" => 0x28,  // VK_DOWN
        "ArrowRight" => 0x27, // VK_RIGHT

        // Numpad
        "NumLock" => 0x90,        // VK_NUMLOCK
        "NumpadDivide" => 0x6F,   // VK_DIVIDE
        "NumpadMultiply" => 0x6A, // VK_MULTIPLY
        "NumpadSubtract" => 0x6D, // VK_SUBTRACT
        "Numpad7" => 0x67,        // VK_NUMPAD7
        "Numpad8" => 0x68,        // VK_NUMPAD8
        "Numpad9" => 0x69,        // VK_NUMPAD9
        "NumpadAdd" => 0x6B,      // VK_ADD
        "Numpad4" => 0x64,        // VK_NUMPAD4
        "Numpad5" => 0x65,        // VK_NUMPAD5
        "Numpad6" => 0x66,        // VK_NUMPAD6
        "Numpad1" => 0x61,        // VK_NUMPAD1
        "Numpad2" => 0x62,        // VK_NUMPAD2
        "Numpad3" => 0x63,        // VK_NUMPAD3
        "NumpadEnter" => 0x0D,    // VK_RETURN (extended; see is_extended_key)
        "Numpad0" => 0x60,        // VK_NUMPAD0
        "NumpadDecimal" => 0x6E,  // VK_DECIMAL

        _ => return None,
    })
}

/// Whether the given DOM `KeyboardEvent.code` corresponds to a Win32
/// "extended" key, which `SendInput` distinguishes via the
/// `KEYEVENTF_EXTENDEDKEY` flag.
///
/// The extended keys are the ones added to the original IBM PC/AT keyboard
/// when the 101/102-key layout introduced a duplicate navigation cluster and
/// dedicated arrow keys to the right of the main block. Without the flag, the
/// VK alone is ambiguous between, e.g., the right and left Ctrl, or the arrow
/// `Up` and numpad `8` (when NumLock is off). Reference: the "Extended-Key
/// Flag" section of the Win32 keyboard input docs.
///
/// We key this off the DOM `code` (physical key position) rather than the VK
/// so that the two keys sharing `VK_RETURN` -- main `Enter` (not extended) and
/// `NumpadEnter` (extended) -- and the two sharing `VK_CONTROL`/`VK_MENU`
/// resolve correctly. This is exactly why injection passes the original
/// `code` string here instead of inferring from the mapped VK.
pub fn is_extended_key(code: &str) -> bool {
    matches!(
        code,
        // Right-hand modifiers (left variants are NOT extended).
        "ControlRight"
            | "AltRight"
            // Navigation cluster (the dedicated block, not the numpad).
            | "Insert"
            | "Delete"
            | "Home"
            | "End"
            | "PageUp"
            | "PageDown"
            // Dedicated arrow keys.
            | "ArrowUp"
            | "ArrowDown"
            | "ArrowLeft"
            | "ArrowRight"
            // Numpad keys that are extended: divide and enter.
            | "NumpadDivide"
            | "NumpadEnter"
            // NumLock and the Windows/Menu keys are extended.
            | "NumLock"
            | "MetaLeft"
            | "MetaRight"
            | "ContextMenu"
            // PrintScreen is extended.
            | "PrintScreen"
    )
}
