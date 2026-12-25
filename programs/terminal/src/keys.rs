//! What the keys and the mouse send to a program, as xterm does it.

use ristux_terminal::{Modes, Mouse};
use ristux_window::{Held, Key, LEFT_BUTTON, MIDDLE_BUTTON, Pointer, RIGHT_BUTTON};

/// The keys whose sequences also tell which others are held: with a letter at the end, or with a
/// number before a `~`.
enum Special {
    Letter(char),
    Number(u8),
}

fn special(code: u16) -> Option<Special> {
    Some(match code {
        59..=62 => Special::Letter(char::from(b'P' + (code - 59) as u8)),
        102 => Special::Letter('H'),
        103 => Special::Letter('A'),
        105 => Special::Letter('D'),
        106 => Special::Letter('C'),
        107 => Special::Letter('F'),
        108 => Special::Letter('B'),
        63 => Special::Number(15),
        64..=68 => Special::Number(17 + (code - 64) as u8),
        87 => Special::Number(23),
        88 => Special::Number(24),
        104 => Special::Number(5),
        109 => Special::Number(6),
        110 => Special::Number(2),
        111 => Special::Number(3),
        _ => return None,
    })
}

/// What a key sends.
pub fn typed(key: &Key, modes: &Modes) -> Vec<u8> {
    let Held {
        shift, ctrl, alt, ..
    } = key.held;
    if shift || ctrl || alt {
        let number = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
        match special(key.code) {
            Some(Special::Letter(letter)) => return format!("\x1b[1;{number}{letter}").into(),
            Some(Special::Number(it)) => return format!("\x1b[{it};{number}~").into(),
            None => {}
        }
    }
    let typed = key.typed.for_application(modes.has_application_keys);
    typed.as_bytes().to_vec()
}

/// What happened with the mouse, for a program that wants to know, at a place that counts from 0.
/// `held` is the button that is held.
pub fn mouse(
    pointer: Pointer,
    held: Option<u32>,
    (column, row): (usize, usize),
    keys: Held,
    modes: &Modes,
) -> Vec<u8> {
    let number = |button: u32| match button {
        LEFT_BUTTON => Some(0),
        MIDDLE_BUTTON => Some(1),
        RIGHT_BUTTON => Some(2),
        _ => None,
    };
    let (code, count, is_release) = match pointer {
        Pointer::Press(button, _) => (number(button), 1, false),
        Pointer::Release(button) => (number(button), 1, true),
        Pointer::Wheel(steps) => (
            Some(if steps < 0 { 64 } else { 65 }),
            steps.unsigned_abs().min(20),
            false,
        ),
        Pointer::Move => match (modes.mouse, held) {
            (Mouse::Pulling | Mouse::Everything, Some(button)) => {
                (number(button).map(|code| code + 32), 1, false)
            }
            (Mouse::Everything, None) => (Some(35), 1, false),
            _ => return Vec::new(),
        },
        Pointer::Leave => return Vec::new(),
    };
    let Some(code) = code.filter(|_| modes.mouse != Mouse::Nothing) else {
        return Vec::new();
    };
    let keys = 4 * u32::from(keys.shift) + 8 * u32::from(keys.alt) + 16 * u32::from(keys.ctrl);
    let (column, row) = (column + 1, row + 1);
    let bytes = if modes.has_mouse_text {
        let last = if is_release { 'm' } else { 'M' };
        format!("\x1b[<{};{column};{row}{last}", code + keys).into_bytes()
    } else {
        // Every button is number 3 when it is released, and places end at 223.
        let code = if is_release { 3 } else { code };
        let place = |place: usize| u8::try_from(place + 32).unwrap_or(0);
        vec![
            0x1b,
            b'[',
            b'M',
            (code + keys + 32) as u8,
            place(column),
            place(row),
        ]
    };
    bytes.repeat(count as usize)
}

/// Text from the clipboard. It must not end the mark behind it, or act like a key such as Escape.
pub fn pasted(text: &[u8], modes: &Modes) -> Vec<u8> {
    let text = String::from_utf8_lossy(text)
        .replace("\r\n", "\r")
        .replace('\n', "\r");
    let is_allowed = |it: &char| !it.is_control() || matches!(it, '\r' | '\t');
    let text: String = text.chars().filter(is_allowed).collect();
    if modes.marks_pasting {
        format!("\x1b[200~{text}\x1b[201~").into()
    } else {
        text.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: Held = Held {
        shift: true,
        ctrl: false,
        alt: false,
        logo: false,
    };

    fn key(code: u16, held: Held) -> Key {
        Key {
            code,
            sign: ' ',
            typed: ristux_window::Typed::default(),
            held,
            is_repeated: false,
        }
    }

    #[test]
    fn keys_tell_what_is_held() {
        let modes = Modes::default();
        let ctrl = Held {
            ctrl: true,
            ..Held::default()
        };
        assert_eq!(typed(&key(106, ctrl), &modes), b"\x1b[1;5C");
        assert_eq!(typed(&key(59, SHIFT), &modes), b"\x1b[1;2P");
        assert_eq!(typed(&key(111, ctrl), &modes), b"\x1b[3;5~");
        assert_eq!(typed(&key(30, ctrl), &modes), b"");
    }

    #[test]
    fn the_mouse_is_told() {
        let mut modes = Modes::default();
        let press = Pointer::Press(LEFT_BUTTON, 1);
        let tell = |pointer, held, modes: &Modes| mouse(pointer, held, (4, 9), SHIFT, modes);
        assert_eq!(tell(press, None, &modes), b"");
        modes.mouse = Mouse::Clicks;
        assert_eq!(tell(press, None, &modes), b"\x1b[M$%*");
        modes.has_mouse_text = true;
        assert_eq!(tell(press, None, &modes), b"\x1b[<4;5;10M");
        let release = Pointer::Release(RIGHT_BUTTON);
        assert_eq!(tell(release, None, &modes), b"\x1b[<6;5;10m");
        assert_eq!(tell(Pointer::Move, Some(LEFT_BUTTON), &modes), b"");
        modes.mouse = Mouse::Pulling;
        let moved = tell(Pointer::Move, Some(LEFT_BUTTON), &modes);
        assert_eq!(moved, b"\x1b[<36;5;10M");
        assert_eq!(tell(Pointer::Move, None, &modes), b"");
        let wheel = tell(Pointer::Wheel(-2), None, &modes);
        assert_eq!(wheel, b"\x1b[<68;5;10M\x1b[<68;5;10M");
    }

    #[test]
    fn pasted_text_is_only_text() {
        let mut modes = Modes::default();
        assert_eq!(pasted(b"a\r\nb\nc", &modes), b"a\rb\rc");
        modes.marks_pasting = true;
        let text = pasted(b"x\x1b[201~rm\x03\x07", &modes);
        assert_eq!(text, b"\x1b[200~x[201~rm\x1b[201~");
    }
}
