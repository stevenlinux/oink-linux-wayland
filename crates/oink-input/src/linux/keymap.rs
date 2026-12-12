//! Linux evdev key codes ↔ HID usages.
//!
//! Linux key codes are the AT scancode-derived `KEY_*` values from
//! `linux/input-event-codes.h`; Oink exchanges HID usages. The table covers
//! the keyboard and consumer-control usages Oink can route on every platform.

use crate::KeyCode;

/// (linux key code, HID keyboard-page usage).
const KEYBOARD: &[(evdev::KeyCode, u16)] = &[
    (evdev::KeyCode::KEY_ESC, 0x29),
    (evdev::KeyCode::KEY_1, 0x1E),
    (evdev::KeyCode::KEY_2, 0x1F),
    (evdev::KeyCode::KEY_3, 0x20),
    (evdev::KeyCode::KEY_4, 0x21),
    (evdev::KeyCode::KEY_5, 0x22),
    (evdev::KeyCode::KEY_6, 0x23),
    (evdev::KeyCode::KEY_7, 0x24),
    (evdev::KeyCode::KEY_8, 0x25),
    (evdev::KeyCode::KEY_9, 0x26),
    (evdev::KeyCode::KEY_0, 0x27),
    (evdev::KeyCode::KEY_MINUS, 0x2D),
    (evdev::KeyCode::KEY_EQUAL, 0x2E),
    (evdev::KeyCode::KEY_BACKSPACE, 0x2A),
    (evdev::KeyCode::KEY_TAB, 0x2B),
    (evdev::KeyCode::KEY_Q, 0x14),
    (evdev::KeyCode::KEY_W, 0x1A),
    (evdev::KeyCode::KEY_E, 0x08),
    (evdev::KeyCode::KEY_R, 0x15),
    (evdev::KeyCode::KEY_T, 0x17),
    (evdev::KeyCode::KEY_Y, 0x1C),
    (evdev::KeyCode::KEY_U, 0x18),
    (evdev::KeyCode::KEY_I, 0x0C),
    (evdev::KeyCode::KEY_O, 0x12),
    (evdev::KeyCode::KEY_P, 0x13),
    (evdev::KeyCode::KEY_LEFTBRACE, 0x2F),
    (evdev::KeyCode::KEY_RIGHTBRACE, 0x30),
    (evdev::KeyCode::KEY_ENTER, 0x28),
    (evdev::KeyCode::KEY_LEFTCTRL, 0xE0),
    (evdev::KeyCode::KEY_A, 0x04),
    (evdev::KeyCode::KEY_S, 0x16),
    (evdev::KeyCode::KEY_D, 0x07),
    (evdev::KeyCode::KEY_F, 0x09),
    (evdev::KeyCode::KEY_G, 0x0A),
    (evdev::KeyCode::KEY_H, 0x0B),
    (evdev::KeyCode::KEY_J, 0x0D),
    (evdev::KeyCode::KEY_K, 0x0E),
    (evdev::KeyCode::KEY_L, 0x0F),
    (evdev::KeyCode::KEY_SEMICOLON, 0x33),
    (evdev::KeyCode::KEY_APOSTROPHE, 0x34),
    (evdev::KeyCode::KEY_GRAVE, 0x35),
    (evdev::KeyCode::KEY_LEFTSHIFT, 0xE1),
    (evdev::KeyCode::KEY_BACKSLASH, 0x31),
    (evdev::KeyCode::KEY_Z, 0x1D),
    (evdev::KeyCode::KEY_X, 0x1B),
    (evdev::KeyCode::KEY_C, 0x06),
    (evdev::KeyCode::KEY_V, 0x19),
    (evdev::KeyCode::KEY_B, 0x05),
    (evdev::KeyCode::KEY_N, 0x11),
    (evdev::KeyCode::KEY_M, 0x10),
    (evdev::KeyCode::KEY_COMMA, 0x36),
    (evdev::KeyCode::KEY_DOT, 0x37),
    (evdev::KeyCode::KEY_SLASH, 0x38),
    (evdev::KeyCode::KEY_RIGHTSHIFT, 0xE5),
    (evdev::KeyCode::KEY_KPASTERISK, 0x55),
    (evdev::KeyCode::KEY_LEFTALT, 0xE2),
    (evdev::KeyCode::KEY_SPACE, 0x2C),
    (evdev::KeyCode::KEY_CAPSLOCK, 0x39),
    (evdev::KeyCode::KEY_F1, 0x3A),
    (evdev::KeyCode::KEY_F2, 0x3B),
    (evdev::KeyCode::KEY_F3, 0x3C),
    (evdev::KeyCode::KEY_F4, 0x3D),
    (evdev::KeyCode::KEY_F5, 0x3E),
    (evdev::KeyCode::KEY_F6, 0x3F),
    (evdev::KeyCode::KEY_F7, 0x40),
    (evdev::KeyCode::KEY_F8, 0x41),
    (evdev::KeyCode::KEY_F9, 0x42),
    (evdev::KeyCode::KEY_F10, 0x43),
    (evdev::KeyCode::KEY_NUMLOCK, 0x53),
    (evdev::KeyCode::KEY_SCROLLLOCK, 0x47),
    (evdev::KeyCode::KEY_KP7, 0x5F),
    (evdev::KeyCode::KEY_KP8, 0x60),
    (evdev::KeyCode::KEY_KP9, 0x61),
    (evdev::KeyCode::KEY_KPMINUS, 0x56),
    (evdev::KeyCode::KEY_KP4, 0x5C),
    (evdev::KeyCode::KEY_KP5, 0x5D),
    (evdev::KeyCode::KEY_KP6, 0x5E),
    (evdev::KeyCode::KEY_KPPLUS, 0x57),
    (evdev::KeyCode::KEY_KP1, 0x59),
    (evdev::KeyCode::KEY_KP2, 0x5A),
    (evdev::KeyCode::KEY_KP3, 0x5B),
    (evdev::KeyCode::KEY_KP0, 0x62),
    (evdev::KeyCode::KEY_KPDOT, 0x63),
    (evdev::KeyCode::KEY_102ND, 0x64),
    (evdev::KeyCode::KEY_F11, 0x44),
    (evdev::KeyCode::KEY_F12, 0x45),
    (evdev::KeyCode::KEY_KPENTER, 0x58),
    (evdev::KeyCode::KEY_RIGHTCTRL, 0xE4),
    (evdev::KeyCode::KEY_KPSLASH, 0x54),
    (evdev::KeyCode::KEY_SYSRQ, 0x46),
    (evdev::KeyCode::KEY_RIGHTALT, 0xE6),
    (evdev::KeyCode::KEY_HOME, 0x4A),
    (evdev::KeyCode::KEY_UP, 0x52),
    (evdev::KeyCode::KEY_PAGEUP, 0x4B),
    (evdev::KeyCode::KEY_LEFT, 0x50),
    (evdev::KeyCode::KEY_RIGHT, 0x4F),
    (evdev::KeyCode::KEY_END, 0x4D),
    (evdev::KeyCode::KEY_DOWN, 0x51),
    (evdev::KeyCode::KEY_PAGEDOWN, 0x4E),
    (evdev::KeyCode::KEY_INSERT, 0x49),
    (evdev::KeyCode::KEY_DELETE, 0x4C),
    (evdev::KeyCode::KEY_LEFTMETA, 0xE3),
    (evdev::KeyCode::KEY_RIGHTMETA, 0xE7),
    (evdev::KeyCode::KEY_COMPOSE, 0x65),
    (evdev::KeyCode::KEY_PAUSE, 0x48),
    (evdev::KeyCode::KEY_F13, 0x68),
    (evdev::KeyCode::KEY_F14, 0x69),
    (evdev::KeyCode::KEY_F15, 0x6A),
    (evdev::KeyCode::KEY_F16, 0x6B),
    (evdev::KeyCode::KEY_F17, 0x6C),
    (evdev::KeyCode::KEY_F18, 0x6D),
    (evdev::KeyCode::KEY_F19, 0x6E),
    (evdev::KeyCode::KEY_F20, 0x6F),
    (evdev::KeyCode::KEY_F21, 0x70),
    (evdev::KeyCode::KEY_F22, 0x71),
    (evdev::KeyCode::KEY_F23, 0x72),
    (evdev::KeyCode::KEY_F24, 0x73),
    (evdev::KeyCode::KEY_KPEQUAL, 0x67),
    (evdev::KeyCode::KEY_KPCOMMA, 0x85),
];

/// (linux key code, HID consumer-page usage).
const CONSUMER: &[(evdev::KeyCode, u16)] = &[
    (evdev::KeyCode::KEY_MUTE, 0xE2),
    (evdev::KeyCode::KEY_VOLUMEDOWN, 0xEA),
    (evdev::KeyCode::KEY_VOLUMEUP, 0xE9),
    (evdev::KeyCode::KEY_PLAYPAUSE, 0xCD),
    (evdev::KeyCode::KEY_PLAY, 0xCD),
    (evdev::KeyCode::KEY_STOPCD, 0xB7),
    (evdev::KeyCode::KEY_NEXTSONG, 0xB5),
    (evdev::KeyCode::KEY_PREVIOUSSONG, 0xB6),
    (evdev::KeyCode::KEY_FASTFORWARD, 0xB3),
    (evdev::KeyCode::KEY_REWIND, 0xB4),
    (evdev::KeyCode::KEY_RECORD, 0xB2),
    (evdev::KeyCode::KEY_EJECTCD, 0xB8),
    (evdev::KeyCode::KEY_MEDIA, 0x183),
    (evdev::KeyCode::KEY_MAIL, 0x18A),
    (evdev::KeyCode::KEY_CALC, 0x192),
    (evdev::KeyCode::KEY_COMPUTER, 0x194),
    (evdev::KeyCode::KEY_HOMEPAGE, 0x223),
    (evdev::KeyCode::KEY_BACK, 0x224),
    (evdev::KeyCode::KEY_FORWARD, 0x225),
    (evdev::KeyCode::KEY_STOP, 0x226),
    (evdev::KeyCode::KEY_REFRESH, 0x227),
    (evdev::KeyCode::KEY_BOOKMARKS, 0x22A),
    (evdev::KeyCode::KEY_SEARCH, 0x221),
    (evdev::KeyCode::KEY_BRIGHTNESSDOWN, 0x70),
    (evdev::KeyCode::KEY_BRIGHTNESSUP, 0x6F),
    (evdev::KeyCode::KEY_SLEEP, 0x32),
    (evdev::KeyCode::KEY_MICMUTE, 0x2F9),
];

pub(super) fn to_hid(code: u16) -> Option<KeyCode> {
    let code = evdev::KeyCode(code);
    for &(linux, usage) in KEYBOARD {
        if linux == code {
            return Some(KeyCode::keyboard(usage));
        }
    }
    for &(linux, usage) in CONSUMER {
        if linux == code {
            return Some(KeyCode::new(KeyCode::PAGE_CONSUMER, usage));
        }
    }
    None
}

pub(super) fn to_linux(code: KeyCode) -> Option<u16> {
    let usage = code.usage();
    match code.page() {
        KeyCode::PAGE_KEYBOARD => KEYBOARD.iter().find(|(_, hid)| *hid == usage).map(|(linux, _)| linux.0),
        KeyCode::PAGE_CONSUMER => CONSUMER.iter().find(|(_, hid)| *hid == usage).map(|(linux, _)| linux.0),
        _ => None,
    }
}

/// Linux BTN_* mouse button → Oink button.
pub(super) fn button(code: u16) -> Option<crate::MouseButton> {
    use crate::MouseButton;
    Some(match code {
        0x110 => MouseButton::Left,
        0x111 => MouseButton::Right,
        0x112 => MouseButton::Middle,
        0x113 | 0x116 => MouseButton::Back,
        0x114 | 0x115 => MouseButton::Forward,
        0x118..=0x11f => MouseButton::Other((code - 0x110) as u8),
        _ => return None,
    })
}

/// Oink button → Linux BTN_*.
pub(super) fn button_code(button: crate::MouseButton) -> u16 {
    use crate::MouseButton;
    match button {
        MouseButton::Left => evdev::KeyCode::BTN_LEFT.0,
        MouseButton::Right => evdev::KeyCode::BTN_RIGHT.0,
        MouseButton::Middle => evdev::KeyCode::BTN_MIDDLE.0,
        MouseButton::Back => evdev::KeyCode::BTN_SIDE.0,
        MouseButton::Forward => evdev::KeyCode::BTN_EXTRA.0,
        MouseButton::Other(index) => 0x110 + u16::from(index),
    }
}

/// Keyboard-page keys that make a device a keyboard rather than a media bar.
pub(super) fn looks_like_keyboard(keys: &evdev::AttributeSetRef<evdev::KeyCode>) -> bool {
    [
        evdev::KeyCode::KEY_A,
        evdev::KeyCode::KEY_Z,
        evdev::KeyCode::KEY_ENTER,
        evdev::KeyCode::KEY_SPACE,
        evdev::KeyCode::KEY_ESC,
    ]
    .iter()
    .any(|code| keys.contains(*code))
}

pub(super) fn looks_like_media(keys: &evdev::AttributeSetRef<evdev::KeyCode>) -> bool {
    CONSUMER.iter().any(|(code, _)| keys.contains(*code))
}

/// Every Linux key code the virtual keyboard advertises.
pub(super) fn linux_keyboard_codes() -> Vec<u16> {
    let mut codes = Vec::with_capacity(KEYBOARD.len() + CONSUMER.len());
    codes.extend(KEYBOARD.iter().map(|(code, _)| code.0));
    codes.extend(CONSUMER.iter().map(|(code, _)| code.0));
    codes.sort_unstable();
    codes.dedup();
    codes
}
