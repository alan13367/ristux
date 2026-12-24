use core::{fmt, fmt::Write, ptr};

use crate::memory::paging::KERNEL_HIGH_BASE;
use crate::{
    arch::x86_64::port,
    drivers::{
        font,
        framebuffer::{self, Cell},
    },
    sync::spinlock::SpinLock,
};

const BUFFER_HEIGHT: usize = 25;
const BUFFER_WIDTH: usize = 80;
const BUFFER_CELLS: usize = BUFFER_HEIGHT * BUFFER_WIDTH;
const TEXT_HEIGHT: usize = BUFFER_HEIGHT - 1;
/// The low address itself is only visible until the first program runs.
const VGA_BUFFER: *mut VgaChar = (KERNEL_HIGH_BASE + 0xb8000) as *mut VgaChar;
const VGA_CRTC_INDEX: u16 = 0x3d4;
const VGA_CRTC_DATA: u16 = 0x3d5;
const DEFAULT_COLOR: u8 = 0x07;
const CSI_MAX_PARAMS: usize = 16;

const BLANK: VgaChar = VgaChar {
    ascii: b' ',
    color: DEFAULT_COLOR,
};

const ANSI_TO_VGA: [u8; 8] = [0, 4, 2, 6, 1, 5, 3, 7];

#[repr(C)]
#[derive(Clone, Copy)]
struct VgaChar {
    ascii: u8,
    color: u8,
}

#[derive(Clone, Copy)]
enum EscapeState {
    Ground,
    Escape,
    Csi,
    /// The next byte chooses a character set, which this console does not have.
    CharacterSet,
    /// A text for the terminal, such as a title. It ends with BEL or an escape sequence.
    Text,
}

/// How text looks. Colors are numbers of the 16 colors of VGA.
#[derive(Clone, Copy)]
struct Style {
    foreground: u8,
    background: u8,
    is_bold: bool,
    is_reversed: bool,
}

impl Style {
    const fn new() -> Self {
        Self {
            foreground: DEFAULT_COLOR & 0x0f,
            background: DEFAULT_COLOR >> 4,
            is_bold: false,
            is_reversed: false,
        }
    }

    fn color(self) -> u8 {
        // Bold text is brighter, because there is only one font.
        let foreground = self.foreground | if self.is_bold { 0x08 } else { 0 };
        match self.is_reversed {
            true => foreground << 4 | self.background,
            false => self.background << 4 | foreground,
        }
    }

    /// The color of a place without text.
    fn blank(self) -> u8 {
        self.background << 4 | self.foreground
    }
}

/// The nearest of the 16 colors to one of 256, as in xterm.
fn nearest_color(number: usize) -> u8 {
    match number {
        0..8 => ANSI_TO_VGA[number],
        8..16 => ANSI_TO_VGA[number - 8] | 0x08,
        16..232 => {
            let level = |value: usize| if value == 0 { 0 } else { 55 + 40 * value };
            let number = number - 16;
            nearest_rgb(level(number / 36), level(number / 6 % 6), level(number % 6))
        }
        _ => {
            let level = 8 + 10 * (number.min(255) - 232);
            nearest_rgb(level, level, level)
        }
    }
}

fn nearest_rgb(red: usize, green: usize, blue: usize) -> u8 {
    let highest = red.max(green).max(blue);
    let lowest = red.min(green).min(blue);
    if highest - lowest < 32 {
        return match highest {
            0..43 => 0,
            43..128 => 8,
            128..213 => 7,
            _ => 15,
        };
    }
    let is_strong = |value: usize| value * 2 > highest;
    let bit = |value: usize, bit: u8| if is_strong(value) { bit } else { 0 };
    let bright = if highest > 212 { 8 } else { 0 };
    bit(red, 4) | bit(green, 2) | bit(blue, 1) | bright
}

static WRITER: SpinLock<VgaWriter> = SpinLock::new(VgaWriter::new());

/// Terminal emulator state and its screen contents. The contents are shown
/// through VGA text memory, or drawn on the framebuffer once there is one.
///
/// It knows the sequences of the console of Linux, so that programs can be started with
/// `TERM=linux`.
#[derive(Clone, Copy)]
pub struct VgaWriter {
    framebuffer: bool,
    column: usize,
    row: usize,
    style: Style,
    /// The first line that scrolls, and the one after the last.
    region: (usize, usize),
    is_cursor_hidden: bool,
    saved_column: usize,
    saved_row: usize,
    saved_style: Style,
    state: EscapeState,
    csi_private: bool,
    /// Whether the sequence has a mark that is not known, so that it means nothing.
    csi_unknown: bool,
    csi_params: [usize; CSI_MAX_PARAMS],
    csi_param_count: usize,
    csi_current: usize,
    csi_has_current: bool,
    alternate_active: bool,
    alternate_saved_column: usize,
    alternate_saved_row: usize,
    screen: [VgaChar; BUFFER_CELLS],
    alternate_screen: [VgaChar; BUFFER_CELLS],
}

impl VgaWriter {
    pub const fn new() -> Self {
        Self {
            framebuffer: false,
            column: 0,
            row: 0,
            style: Style::new(),
            region: (0, TEXT_HEIGHT),
            is_cursor_hidden: false,
            saved_column: 0,
            saved_row: 0,
            saved_style: Style::new(),
            state: EscapeState::Ground,
            csi_private: false,
            csi_unknown: false,
            csi_params: [0; CSI_MAX_PARAMS],
            csi_param_count: 0,
            csi_current: 0,
            csi_has_current: false,
            alternate_active: false,
            alternate_saved_column: 0,
            alternate_saved_row: 0,
            screen: [BLANK; BUFFER_CELLS],
            alternate_screen: [BLANK; BUFFER_CELLS],
        }
    }

    fn write_byte(&mut self, byte: u8) {
        match self.state {
            EscapeState::Ground => self.write_ground(byte),
            EscapeState::Escape => self.write_escape(byte),
            EscapeState::Csi => self.write_csi(byte),
            EscapeState::CharacterSet => self.state = EscapeState::Ground,
            EscapeState::Text => match byte {
                0x07 => self.state = EscapeState::Ground,
                0x1b => self.state = EscapeState::Escape,
                _ => {}
            },
        }
    }

    fn write_ground(&mut self, byte: u8) {
        match byte {
            0x1b => self.state = EscapeState::Escape,
            b'\n' => self.new_line(),
            b'\r' => self.column = 0,
            b'\x08' | 0x7f => self.backspace(),
            b'\t' => {
                let spaces = 8 - (self.column % 8);
                for _ in 0..spaces {
                    self.write_printable(b' ');
                }
            }
            0x20..=0x7e => self.write_printable(byte),
            // The bell, and what only filled time on old terminals.
            0x00 | 0x07 | 0x0e | 0x0f => {}
            _ => self.write_printable(font::UNKNOWN),
        }
    }

    fn write_escape(&mut self, byte: u8) {
        self.state = EscapeState::Ground;
        match byte {
            b'[' => self.begin_csi(),
            b'(' | b')' | b'*' | b'+' | b'#' | b'%' => self.state = EscapeState::CharacterSet,
            b']' | b'P' | b'^' | b'_' | b'X' => self.state = EscapeState::Text,
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.next_row(),
            b'E' => self.new_line(),
            b'M' if self.row == self.region.0 => self.scroll_down(self.region.0, 1),
            b'M' => self.cursor_up(1),
            b'c' => self.reset_terminal(),
            0x1b => self.state = EscapeState::Escape,
            _ => {}
        }
    }

    fn write_csi(&mut self, byte: u8) {
        match byte {
            b'?' if self.csi_param_count == 0 && !self.csi_has_current => {
                self.csi_private = true;
            }
            b'0'..=b'9' => {
                self.csi_has_current = true;
                self.csi_current = self
                    .csi_current
                    .saturating_mul(10)
                    .saturating_add((byte - b'0') as usize)
                    .min(9999);
            }
            b';' | b':' => self.push_csi_param(),
            0x20..=0x2f | 0x3c..=0x3f => self.csi_unknown = true,
            0x40..=0x7e => {
                self.state = EscapeState::Ground;
                if !self.csi_unknown {
                    self.finish_csi(byte);
                }
            }
            0x1b => self.state = EscapeState::Escape,
            _ => self.state = EscapeState::Ground,
        }
    }

    fn write_printable(&mut self, byte: u8) {
        if self.column >= BUFFER_WIDTH {
            self.new_line();
        }

        self.write_at(self.row, self.column, byte);
        self.column += 1;
    }

    fn new_line(&mut self) {
        self.column = 0;
        self.next_row();
    }

    fn next_row(&mut self) {
        if self.row + 1 == self.region.1 {
            self.scroll_up(self.region.0, 1);
        } else if self.row + 1 < TEXT_HEIGHT {
            self.row += 1;
        }
    }

    /// Moves the lines from `top` to the end of the region up. New ones appear below.
    fn scroll_up(&mut self, top: usize, count: usize) {
        let bottom = self.region.1;
        let count = count.min(bottom - top);
        for row in top..bottom - count {
            self.copy_row(row + count, row);
        }
        for row in bottom - count..bottom {
            self.clear_row(row);
        }
    }

    /// Moves the lines from `top` to the end of the region down. New ones appear above.
    fn scroll_down(&mut self, top: usize, count: usize) {
        let bottom = self.region.1;
        let count = count.min(bottom - top);
        for row in (top + count..bottom).rev() {
            self.copy_row(row - count, row);
        }
        for row in top..top + count {
            self.clear_row(row);
        }
    }

    fn copy_row(&mut self, from: usize, to: usize) {
        for column in 0..BUFFER_WIDTH {
            self.write_char_at(to, column, self.read_at(from, column));
        }
    }

    /// Whether the cursor is in the lines that scroll.
    fn is_in_region(&self) -> bool {
        (self.region.0..self.region.1).contains(&self.row)
    }

    /// Makes room for characters at the cursor.
    fn insert_characters(&mut self, count: usize) {
        let start = self.column.min(BUFFER_WIDTH - 1);
        let count = count.min(BUFFER_WIDTH - start);
        for column in (start + count..BUFFER_WIDTH).rev() {
            let moved = self.read_at(self.row, column - count);
            self.write_char_at(self.row, column, moved);
        }
        self.clear_columns(self.row, start, start + count);
    }

    fn delete_characters(&mut self, count: usize) {
        let start = self.column.min(BUFFER_WIDTH - 1);
        let count = count.min(BUFFER_WIDTH - start);
        for column in start..BUFFER_WIDTH - count {
            let moved = self.read_at(self.row, column + count);
            self.write_char_at(self.row, column, moved);
        }
        self.clear_columns(self.row, BUFFER_WIDTH - count, BUFFER_WIDTH);
    }

    fn backspace(&mut self) {
        if self.column > 0 {
            self.column -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.column = BUFFER_WIDTH - 1;
        }
    }

    fn clear_row(&mut self, row: usize) {
        self.clear_columns(row, 0, BUFFER_WIDTH);
    }

    fn clear_columns(&mut self, row: usize, start: usize, end: usize) {
        let blank = VgaChar {
            ascii: b' ',
            color: self.style.blank(),
        };
        for column in start..end.min(BUFFER_WIDTH) {
            self.write_char_at(row, column, blank);
        }
    }

    fn clear(&mut self) {
        for row in 0..BUFFER_HEIGHT {
            self.clear_row(row);
        }
        self.column = 0;
        self.row = 0;
    }

    fn init_cursor(&self) {
        unsafe {
            port::outb(VGA_CRTC_INDEX, 0x0a);
            port::outb(VGA_CRTC_DATA, 0x0e);
            port::outb(VGA_CRTC_INDEX, 0x0b);
            port::outb(VGA_CRTC_DATA, 0x0f);
        }
        self.update_cursor();
    }

    /// Shows pending changes and the cursor.
    fn update_cursor(&self) {
        if self.framebuffer {
            let cells = self.screen.iter().map(|ch| Cell {
                ascii: ch.ascii,
                color: ch.color,
            });
            let column = self.column.min(BUFFER_WIDTH - 1);
            let cursor = (!self.is_cursor_hidden).then_some(self.row * BUFFER_WIDTH + column);
            framebuffer::present(cells, cursor);
            return;
        }
        let pos = (self.row * BUFFER_WIDTH + self.column.min(BUFFER_WIDTH - 1)) as u16;
        unsafe {
            port::outb(VGA_CRTC_INDEX, 0x0a);
            port::outb(
                VGA_CRTC_DATA,
                if self.is_cursor_hidden { 0x2e } else { 0x0e },
            );
            port::outb(VGA_CRTC_INDEX, 0x0f);
            port::outb(VGA_CRTC_DATA, pos as u8);
            port::outb(VGA_CRTC_INDEX, 0x0e);
            port::outb(VGA_CRTC_DATA, (pos >> 8) as u8);
        }
    }

    fn reset_terminal(&mut self) {
        self.style = Style::new();
        self.region = (0, TEXT_HEIGHT);
        self.is_cursor_hidden = false;
        self.saved_column = 0;
        self.saved_row = 0;
        self.saved_style = Style::new();
        self.state = EscapeState::Ground;
        self.alternate_active = false;
        self.clear();
    }

    fn write_at(&mut self, row: usize, column: usize, byte: u8) {
        self.write_char_at(
            row,
            column,
            VgaChar {
                ascii: byte,
                color: self.style.color(),
            },
        );
    }

    fn write_char_at(&mut self, row: usize, column: usize, ch: VgaChar) {
        self.write_index(row * BUFFER_WIDTH + column, ch);
    }

    fn read_at(&self, row: usize, column: usize) -> VgaChar {
        self.read_index(row * BUFFER_WIDTH + column)
    }

    fn read_index(&self, index: usize) -> VgaChar {
        self.screen[index]
    }

    fn write_index(&mut self, index: usize, ch: VgaChar) {
        self.screen[index] = ch;
        if !self.framebuffer {
            unsafe {
                let ascii = font::code_page_437(ch.ascii);
                ptr::write_volatile(VGA_BUFFER.add(index), VgaChar { ascii, ..ch });
            }
        }
    }

    fn begin_csi(&mut self) {
        self.state = EscapeState::Csi;
        self.csi_private = false;
        self.csi_unknown = false;
        self.csi_params = [0; CSI_MAX_PARAMS];
        self.csi_param_count = 0;
        self.csi_current = 0;
        self.csi_has_current = false;
    }

    fn push_csi_param(&mut self) {
        if self.csi_param_count < CSI_MAX_PARAMS {
            self.csi_params[self.csi_param_count] = if self.csi_has_current {
                self.csi_current
            } else {
                0
            };
            self.csi_param_count += 1;
        }
        self.csi_current = 0;
        self.csi_has_current = false;
    }

    fn finish_csi(&mut self, final_byte: u8) {
        if self.csi_has_current || self.csi_param_count > 0 {
            self.push_csi_param();
        }

        match final_byte {
            b'A' => self.cursor_up(self.param_or(0, 1)),
            b'B' => self.cursor_down(self.param_or(0, 1)),
            b'C' => self.cursor_forward(self.param_or(0, 1)),
            b'D' => self.cursor_back(self.param_or(0, 1)),
            b'E' => {
                self.cursor_down(self.param_or(0, 1));
                self.column = 0;
            }
            b'F' => {
                self.cursor_up(self.param_or(0, 1));
                self.column = 0;
            }
            b'G' | b'`' => self.set_column(self.param_or(0, 1)),
            b'H' | b'f' => self.set_cursor(self.param_or(0, 1), self.param_or(1, 1)),
            b'd' => self.set_cursor(self.param_or(0, 1), self.column + 1),
            b'L' if self.is_in_region() => self.scroll_down(self.row, self.param_or(0, 1)),
            b'M' if self.is_in_region() => self.scroll_up(self.row, self.param_or(0, 1)),
            b'S' if !self.csi_private => self.scroll_up(self.region.0, self.param_or(0, 1)),
            b'T' => self.scroll_down(self.region.0, self.param_or(0, 1)),
            b'@' => self.insert_characters(self.param_or(0, 1)),
            b'P' => self.delete_characters(self.param_or(0, 1)),
            b'X' => {
                let start = self.column.min(BUFFER_WIDTH - 1);
                self.clear_columns(self.row, start, start + self.param_or(0, 1));
            }
            b'r' if !self.csi_private => {
                let bottom = self.param_or(1, TEXT_HEIGHT).min(TEXT_HEIGHT);
                let top = self.param_or(0, 1) - 1;
                if top + 1 < bottom {
                    self.region = (top, bottom);
                    self.set_cursor(1, 1);
                }
            }
            b'J' => self.erase_display(self.param_or_zero(0)),
            b'K' => self.erase_line(self.param_or_zero(0)),
            b'm' => self.set_graphics(),
            b's' if !self.csi_private => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'h' if self.csi_private => self.set_private_mode(true),
            b'l' if self.csi_private => self.set_private_mode(false),
            _ => {}
        }
    }

    fn param_or(&self, index: usize, default: usize) -> usize {
        let value = self.param_or_zero(index);
        if value == 0 { default } else { value }
    }

    fn param_or_zero(&self, index: usize) -> usize {
        if index < self.csi_param_count {
            self.csi_params[index]
        } else {
            0
        }
    }

    fn set_cursor(&mut self, row: usize, column: usize) {
        self.row = row.saturating_sub(1).min(TEXT_HEIGHT - 1);
        self.column = column.saturating_sub(1).min(BUFFER_WIDTH - 1);
    }

    fn set_column(&mut self, column: usize) {
        self.column = column.saturating_sub(1).min(BUFFER_WIDTH - 1);
    }

    fn cursor_up(&mut self, count: usize) {
        self.row = self.row.saturating_sub(count);
    }

    fn cursor_down(&mut self, count: usize) {
        self.row = (self.row + count).min(TEXT_HEIGHT - 1);
    }

    fn cursor_forward(&mut self, count: usize) {
        self.column = (self.column + count).min(BUFFER_WIDTH - 1);
    }

    fn cursor_back(&mut self, count: usize) {
        self.column = self.column.saturating_sub(count);
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.clear_columns(self.row, self.column, BUFFER_WIDTH);
                for row in self.row + 1..BUFFER_HEIGHT {
                    self.clear_row(row);
                }
            }
            1 => {
                for row in 0..self.row {
                    self.clear_row(row);
                }
                self.clear_columns(self.row, 0, self.column + 1);
            }
            2 => {
                for row in 0..BUFFER_HEIGHT {
                    self.clear_row(row);
                }
            }
            // 3 is for the lines that have left the screen, which nobody keeps.
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: usize) {
        match mode {
            0 => self.clear_columns(self.row, self.column, BUFFER_WIDTH),
            1 => self.clear_columns(self.row, 0, self.column + 1),
            2 => self.clear_row(self.row),
            _ => {}
        }
    }

    fn set_graphics(&mut self) {
        let count = self.csi_param_count.max(1);
        let params = self.csi_params;
        let mut params = params[..count].iter().copied();
        while let Some(param) = params.next() {
            match param {
                0 => self.style = Style::new(),
                1 => self.style.is_bold = true,
                7 => self.style.is_reversed = true,
                21 | 22 => self.style.is_bold = false,
                27 => self.style.is_reversed = false,
                30..=37 => self.style.foreground = ANSI_TO_VGA[param - 30],
                39 => self.style.foreground = Style::new().foreground,
                40..=47 => self.style.background = ANSI_TO_VGA[param - 40],
                49 => self.style.background = Style::new().background,
                90..=97 => self.style.foreground = ANSI_TO_VGA[param - 90] | 0x08,
                100..=107 => self.style.background = ANSI_TO_VGA[param - 100] | 0x08,
                38 | 48 => {
                    let mut next = || params.next().unwrap_or(0);
                    let color = match next() {
                        5 => nearest_color(next()),
                        2 => nearest_rgb(next(), next(), next()),
                        _ => return,
                    };
                    match param {
                        38 => self.style.foreground = color,
                        _ => self.style.background = color,
                    }
                }
                _ => {}
            }
        }
    }

    fn save_cursor(&mut self) {
        self.saved_row = self.row;
        self.saved_column = self.column;
        self.saved_style = self.style;
    }

    fn restore_cursor(&mut self) {
        self.row = self.saved_row.min(TEXT_HEIGHT - 1);
        self.column = self.saved_column.min(BUFFER_WIDTH - 1);
        self.style = self.saved_style;
    }

    fn set_private_mode(&mut self, enabled: bool) {
        for index in 0..self.csi_param_count {
            match self.csi_params[index] {
                47 | 1047 | 1049 => {
                    if enabled {
                        self.enter_alternate_screen();
                    } else {
                        self.leave_alternate_screen();
                    }
                }
                25 => self.is_cursor_hidden = !enabled,
                1048 if enabled => self.save_cursor(),
                1048 => self.restore_cursor(),
                _ => {}
            }
        }
    }

    fn enter_alternate_screen(&mut self) {
        if self.alternate_active {
            self.clear();
            return;
        }
        for index in 0..BUFFER_CELLS {
            self.alternate_screen[index] = self.read_index(index);
        }
        self.alternate_saved_row = self.row;
        self.alternate_saved_column = self.column;
        self.alternate_active = true;
        self.clear();
    }

    fn leave_alternate_screen(&mut self) {
        if !self.alternate_active {
            return;
        }
        for index in 0..BUFFER_CELLS {
            self.write_index(index, self.alternate_screen[index]);
        }
        self.row = self.alternate_saved_row.min(TEXT_HEIGHT - 1);
        self.column = self.alternate_saved_column.min(BUFFER_WIDTH - 1);
        self.alternate_active = false;
        self.region = (0, TEXT_HEIGHT);
    }
}

impl Write for VgaWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for character in s.chars() {
            if character.is_ascii() {
                self.write_byte(character as u8);
            } else {
                self.state = EscapeState::Ground;
                self.write_printable(font::encode(character));
            }
        }
        self.update_cursor();
        Ok(())
    }
}

pub fn init_cursor() {
    WRITER.lock().init_cursor();
}

/// Moves the console, including what it already shows, to the framebuffer.
pub fn use_framebuffer() {
    let mut writer = WRITER.lock();
    writer.framebuffer = true;
    writer.update_cursor();
}

pub fn clear_screen() {
    let mut writer = WRITER.lock();
    writer.clear();
    writer.update_cursor();
}

pub fn write_fmt(args: fmt::Arguments<'_>) -> fmt::Result {
    WRITER.lock().write_fmt(args)
}

pub fn write_str(s: &str) -> fmt::Result {
    WRITER.lock().write_str(s)
}

pub fn self_test() -> bool {
    let mut writer = WRITER.lock();
    let saved = *writer;

    writer.reset_terminal();
    let _ = writer.write_str("ab\x1b[2;4Hc");
    let cursor_move_ok = writer.read_at(1, 3).ascii == b'c';
    let _ = writer.write_str("\x1b[31mR");
    let red_ok = writer.read_at(1, 4).color & 0x0f == 4;
    let _ = writer.write_str("\x1b[2J");
    let clear_ok = writer.row == 1 && writer.column == 5 && writer.read_at(1, 3).ascii == b' ';
    let _ = writer.write_str("\x1b[H");
    let _ = writer.write_str("p\x1b[?1049hALT\x1b[?1049l");
    let alternate_ok = !writer.alternate_active && writer.read_at(0, 0).ascii == b'p';
    writer.reset_terminal();
    for _ in 0..(BUFFER_HEIGHT + 2) {
        let _ = writer.write_str("$\n");
    }
    let bottom_margin_ok =
        writer.row == TEXT_HEIGHT - 1 && writer.read_at(BUFFER_HEIGHT - 1, 0).ascii == b' ';

    let mut looks = |text: &str, expected: &[u8]| {
        writer.reset_terminal();
        let _ = writer.write_str(text);
        (0..)
            .zip(expected)
            .all(|(column, byte)| writer.read_at(0, column).ascii == *byte)
    };
    let first_color = |writer: &VgaWriter| writer.read_at(0, 0).color;
    // Titles, character sets, and sequences that are not known leave nothing behind.
    let silent_ok = looks(
        "\x1b]0;title\x07\x1b(B\x1b[>4;2m\x1b[2 q\x1b]8;;x\x1b\\ok",
        b"ok ",
    );
    let edit_ok = looks("abcdef\x1b[1;3H\x1b[2P\x1b[1;2H\x1b[@X", b"aXbef ")
        && looks("abc\x1b[2X\x1b[1;2H\x1b[X", b"a c")
        && looks("one\r\ntwo\x1b[H\x1b[M", b"two")
        && looks("one\x1b[H\x1b[L\x1b[2;1H\x1bM\x1bMzero", b"zero");
    // The first line is outside of the lines that scroll.
    let region_ok = looks("top\x1b[2;4r\x1b[4;1Ha\nb\nc\nd", b"top")
        && writer.read_at(1, 0).ascii == b'b'
        && writer.read_at(4, 0).ascii == b' ';
    let _ = writer.write_str("\x1bc\x1b[1;7;32mx");
    let reverse_ok = first_color(&writer) == 0xa0;
    let _ = writer.write_str("\x1bc\x1b[38;5;196;48;2;0;0;170mx\x1b[0m");
    let many_ok = first_color(&writer) == 0x1c && writer.style.color() == DEFAULT_COLOR;
    let color_ok = red_ok && reverse_ok && many_ok;

    for index in 0..BUFFER_CELLS {
        writer.write_index(index, saved.screen[index]);
    }
    *writer = saved;
    writer.update_cursor();

    let ok = cursor_move_ok
        && color_ok
        && clear_ok
        && alternate_ok
        && bottom_margin_ok
        && silent_ok
        && edit_ok
        && region_ok;
    if !ok {
        let _ = crate::drivers::serial::write_fmt(format_args!(
            "VGA ANSI self-test detail: cursor={} color={} clear={} alternate={} bottom_margin={} silent={} edit={} region={}\n",
            cursor_move_ok,
            color_ok,
            clear_ok,
            alternate_ok,
            bottom_margin_ok,
            silent_ok,
            edit_ok,
            region_ok
        ));
    }
    ok
}
