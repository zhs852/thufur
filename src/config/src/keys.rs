use std::time::Duration;

/// The pause after each character typed as keys. A character's keys go to
/// the guest back to back, and its keyboard queues them (64 USB reports,
/// 256 PS/2 bytes) for a guest that reads slowly; the pause keeps a long
/// text from outrunning that queue, which drops what does not fit.
pub const TYPING_PACE: Duration = Duration::from_millis(15);

/// Maps an Apple physical key code to its USB HID keyboard usage.
pub fn usage(code: u16) -> Option<u8> {
    Some(match code {
        0 => 0x04,
        1 => 0x16,
        2 => 0x07,
        3 => 0x09,
        4 => 0x0b,
        5 => 0x0a,
        6 => 0x1d,
        7 => 0x1b,
        8 => 0x06,
        9 => 0x19,
        10 => 0x64,
        11 => 0x05,
        12 => 0x14,
        13 => 0x1a,
        14 => 0x08,
        15 => 0x15,
        16 => 0x1c,
        17 => 0x17,
        18 => 0x1e,
        19 => 0x1f,
        20 => 0x20,
        21 => 0x21,
        22 => 0x23,
        23 => 0x22,
        24 => 0x2e,
        25 => 0x26,
        26 => 0x24,
        27 => 0x2d,
        28 => 0x25,
        29 => 0x27,
        30 => 0x30,
        31 => 0x12,
        32 => 0x18,
        33 => 0x2f,
        34 => 0x0c,
        35 => 0x13,
        36 => 0x28,
        37 => 0x0f,
        38 => 0x0d,
        39 => 0x34,
        40 => 0x0e,
        41 => 0x33,
        42 => 0x31,
        43 => 0x36,
        44 => 0x38,
        45 => 0x11,
        46 => 0x10,
        47 => 0x37,
        48 => 0x2b,
        49 => 0x2c,
        50 => 0x35,
        51 => 0x2a,
        53 => 0x29,
        54 => 0xe7,
        55 => 0xe3,
        56 => 0xe1,
        57 => 0x39,
        58 => 0xe2,
        59 => 0xe0,
        60 => 0xe5,
        61 => 0xe6,
        62 => 0xe4,
        65 => 0x63,
        67 => 0x55,
        69 => 0x57,
        71 => 0x53,
        75 => 0x54,
        76 => 0x58,
        78 => 0x56,
        81 => 0x67,
        82 => 0x62,
        83 => 0x59,
        84 => 0x5a,
        85 => 0x5b,
        86 => 0x5c,
        87 => 0x5d,
        88 => 0x5e,
        89 => 0x5f,
        91 => 0x60,
        92 => 0x61,
        96 => 0x3e,
        97 => 0x3f,
        98 => 0x40,
        99 => 0x3c,
        100 => 0x41,
        101 => 0x42,
        103 => 0x44,
        105 => 0x68,
        106 => 0x6b,
        107 => 0x69,
        109 => 0x43,
        111 => 0x45,
        113 => 0x6a,
        114 => 0x49,
        115 => 0x4a,
        116 => 0x4b,
        117 => 0x4c,
        118 => 0x3d,
        119 => 0x4d,
        120 => 0x3b,
        121 => 0x4e,
        122 => 0x3a,
        123 => 0x50,
        124 => 0x4f,
        125 => 0x51,
        126 => 0x52,
        _ => return None,
    })
}

/// The USB keyboard usage of a character on a US layout, and whether it
/// needs shift.
pub fn character(character: char) -> Option<(u8, bool)> {
    const PLAIN: &str = "1234567890\n\t -=[]\\;'`,./";
    const SHIFTED: &str = "!@#$%^&*()\0\0\0_+{}|:\"~<>?";
    const USAGES: [u8; 21] = [
        0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2b, 0x2c, 0x2d, 0x2e,
        0x2f, 0x30, 0x31, 0x33, 0x34, 0x35,
    ];
    if character.is_ascii_alphabetic() {
        let letter = character.to_ascii_lowercase() as u8 - b'a';
        return Some((0x04 + letter, character.is_ascii_uppercase()));
    }
    let (index, shift) = match PLAIN.chars().position(|c| c == character) {
        Some(index) => (index, false),
        None => (
            SHIFTED.chars().position(|c| c == character && c != '\0')?,
            true,
        ),
    };
    let usage = match index {
        0..21 => USAGES[index],
        21 => 0x36,
        22 => 0x37,
        _ => 0x38,
    };
    Some((usage, shift))
}
