//! NKMS's evdev → macOS virtual key code (`kVK_*`) map, for a US layout.

use super::Modifiers;

/// A modifier's `kVK` and flag, with NKMS's Alt→Command and Meta→Option.
pub fn modifier(code: u16) -> Option<(u16, Modifiers)> {
    Some(match code {
        29 => (59, Modifiers::CONTROL),    // LEFTCTRL
        97 => (62, Modifiers::CONTROL),    // RIGHTCTRL
        42 => (56, Modifiers::SHIFT),      // LEFTSHIFT
        54 => (60, Modifiers::SHIFT),      // RIGHTSHIFT
        56 => (55, Modifiers::COMMAND),    // LEFTALT
        100 => (54, Modifiers::COMMAND),   // RIGHTALT
        125 => (58, Modifiers::ALTERNATE), // LEFTMETA
        126 => (61, Modifiers::ALTERNATE), // RIGHTMETA
        _ => return None,
    })
}

/// Any other key's `kVK`. Keys with none (media keys, for one) aren't
/// played, as in NKMS.
pub fn kvk(code: u16) -> Option<u16> {
    Some(match code {
        1 => 53,
        2 => 18,
        3 => 19,
        4 => 20,
        5 => 21,
        6 => 23,
        7 => 22,
        8 => 26,
        9 => 28,
        10 => 25,
        11 => 29,
        12 => 27,
        13 => 24,
        14 => 51,
        15 => 48,
        16 => 12,
        17 => 13,
        18 => 14,
        19 => 15,
        20 => 17,
        21 => 16,
        22 => 32,
        23 => 34,
        24 => 31,
        25 => 35,
        26 => 33,
        27 => 30,
        28 => 36,
        30 => 0,
        31 => 1,
        32 => 2,
        33 => 3,
        34 => 5,
        35 => 4,
        36 => 38,
        37 => 40,
        38 => 37,
        39 => 41,
        40 => 39,
        41 => 50,
        43 => 42,
        44 => 6,
        45 => 7,
        46 => 8,
        47 => 9,
        48 => 11,
        49 => 45,
        50 => 46,
        51 => 43,
        52 => 47,
        53 => 44,
        55 => 67,
        57 => 49,
        58 => 57,
        59 => 122,
        60 => 120,
        61 => 99,
        62 => 118,
        63 => 96,
        64 => 97,
        65 => 98,
        66 => 100,
        67 => 101,
        68 => 109,
        69 => 71,
        70 => 107,
        71 => 89,
        72 => 91,
        73 => 92,
        74 => 78,
        75 => 86,
        76 => 87,
        77 => 88,
        78 => 69,
        79 => 83,
        80 => 84,
        81 => 85,
        82 => 82,
        83 => 65,
        87 => 103,
        88 => 111,
        96 => 76,
        98 => 75,
        102 => 115,
        103 => 126,
        104 => 116,
        105 => 123,
        106 => 124,
        107 => 119,
        108 => 125,
        109 => 121,
        110 => 114,
        111 => 117,
        _ => return None,
    })
}
