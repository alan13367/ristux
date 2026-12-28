//! What HDMI tells a TV about the picture, as "infoframes".

use crate::mode::Mode;

/// Three bytes that say what it is, one that is free for the chip, a checksum, and the content.
fn message<const N: usize>(kind: u8, version: u8, content: [u8; N]) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[..3].copy_from_slice(&[kind, version, N as u8]);
    bytes[5..5 + N].copy_from_slice(&content);
    let sum = bytes.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte));
    bytes[4] = sum.wrapping_neg();
    bytes
}

/// The picture has red, green, and blue, without parts that a TV may cut off. `has_range` is
/// whether the TV knows the part about colors from 0 to 255.
pub fn about_picture(mode: &Mode, has_range: bool, has_registers: bool) -> [u8; 32] {
    const NOT_CUT: u8 = 2;
    const HAS_SHAPE: u8 = 1 << 4;
    const SAME_SHAPE: u8 = 8;
    const ALL_COLORS: u8 = 2 << 2;
    let is_wide = mode.width() * 3 > mode.height() * 4;
    let shape = if is_wide { 2 << 4 } else { 1 << 4 };
    // HDMI 1.4 has other numbers for these, in the message below.
    let is_other = matches!(mode.code, 93..=95) && !has_registers;
    let code = if is_other { 0 } else { mode.code };
    let mut content = [0; 13];
    content[0] = HAS_SHAPE | NOT_CUT;
    content[1] = shape | SAME_SHAPE;
    content[2] = if has_range { ALL_COLORS } else { 0 };
    content[3] = code;
    message(0x82, 2, content)
}

/// The number that HDMI 1.4 has for a picture with 2160 lines, if it is one of those.
pub fn about_ultra_hd(mode: &Mode) -> Option<[u8; 32]> {
    const HAS_NUMBER: u8 = 1 << 5;
    let number = match mode.code {
        95 => 1,
        94 => 2,
        93 => 3,
        _ => return None,
    };
    Some(message(0x81, 1, [0x03, 0x0c, 0x00, HAS_NUMBER, number]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn they_add_up() {
        let mode = Mode::of_tv(97).unwrap();
        let bytes = about_picture(&mode, true, true);
        assert_eq!(bytes[..4], [0x82, 2, 13, 0]);
        assert_eq!(bytes[5..9], [0x12, 0x28, 0x08, 97]);
        assert_eq!(bytes.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte)), 0);
        assert_eq!(about_ultra_hd(&mode), None);
        let mode = Mode::of_tv(95).unwrap();
        assert_eq!(about_picture(&mode, false, false)[8], 0);
        assert_eq!(about_picture(&mode, false, true)[8], 95);
        assert_eq!(about_ultra_hd(&mode).unwrap()[5..10], [3, 12, 0, 0x20, 1]);
    }
}
