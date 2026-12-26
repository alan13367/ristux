//! The colors of everything, by what they are for.

use ristux_settings::Desktop;

/// What a color is for. The theme says which one that is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Paint {
    #[default]
    Text,
    /// Less important text.
    Dim,
    /// What is chosen, or what most people want.
    Accent,
    OnAccent,
    /// Behind everything.
    Window,
    /// Lists and groups on it.
    Raised,
    /// Where one can type.
    Field,
    Border,
    /// Over something else, while the pointer is there or a button is held.
    Hovered,
    Pressed,
    /// Behind what is chosen, with text of the usual color.
    Chosen,
    /// The panel and the menus of the desktop, which let a little through.
    Panel,
    Danger,
    /// Words of a programming language, texts in it, and numbers.
    Keyword,
    Literal,
    Number,
    /// Behind what was looked for.
    Found,
    /// With opacity, red, green, and blue.
    Own(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub is_dark: bool,
    pub accent: u32,
    pub text_size: f32,
}

impl Default for Theme {
    fn default() -> Self {
        Self::new(&Desktop::default())
    }
}

/// Multiplies a color with its opacity.
pub fn multiplied(color: u32) -> u32 {
    let opacity = color >> 24;
    ristux_drawing::text::fade(color | 0xff00_0000, opacity as u8)
}

/// A color between two others, both as red, green, and blue.
pub fn mix(one: u32, two: u32, part: f32) -> u32 {
    let value = |shift: u32| {
        let value = |color: u32| (color >> shift & 0xff) as f32;
        ((value(one) + (value(two) - value(one)) * part) as u32) << shift
    };
    value(16) | value(8) | value(0)
}

/// How bright a color looks, from 0 to 1.
pub fn brightness(color: u32) -> f32 {
    let part = |shift: u32| (color >> shift & 0xff) as f32 / 255.0;
    0.299 * part(16) + 0.587 * part(8) + 0.114 * part(0)
}

impl Theme {
    pub fn new(desktop: &Desktop) -> Self {
        Self {
            is_dark: desktop.is_dark,
            accent: desktop.accent,
            text_size: desktop.text_size,
        }
    }

    /// The color, multiplied with its opacity.
    pub fn color(&self, paint: Paint) -> u32 {
        const OPAQUE: u32 = 0xff00_0000;
        let pick = |dark: u32, light: u32| if self.is_dark { dark } else { light };
        let color = match paint {
            Paint::Text => pick(0xffe7_eaf0, 0xff1c_2027),
            Paint::Dim => pick(0xff98_a1b1, 0xff62_6b7a),
            Paint::Accent => OPAQUE | self.accent,
            Paint::OnAccent if brightness(self.accent) > 0.62 => 0xff10_1318,
            Paint::OnAccent => 0xffff_ffff,
            Paint::Window => pick(0xff1b_1f27, 0xfff4_f5f8),
            Paint::Raised => pick(0xff25_2a34, 0xffff_ffff),
            Paint::Field => pick(0xff14_171d, 0xffff_ffff),
            Paint::Border => pick(0xff39_4050, 0xffd3_d8e0),
            Paint::Hovered => pick(0x14ff_ffff, 0x0f00_0000),
            Paint::Pressed => pick(0x26ff_ffff, 0x1f00_0000),
            Paint::Chosen => {
                let below = pick(0x25_2a34, 0xff_ffff);
                OPAQUE | mix(below, self.accent, if self.is_dark { 0.34 } else { 0.2 })
            }
            Paint::Panel => pick(0xeb18_1c24, 0xf0f7_f8fa),
            Paint::Danger => pick(0xffe5_5561, 0xffc9_2f3d),
            Paint::Keyword => pick(0xffc7_9bf2, 0xff83_35b0),
            Paint::Literal => pick(0xff95_cc87, 0xff2c_762f),
            Paint::Number => pick(0xffe3_ac70, 0xff9c_5200),
            Paint::Found => pick(0x55ff_c83d, 0x66ff_c21a),
            Paint::Own(color) => color,
        };
        multiplied(color)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_can_be_read_on_all_colors() {
        for is_dark in [true, false] {
            for accent in [0xff_ff_80, 0x4c_8d_ff, 0x10_10_40] {
                let theme = Theme {
                    is_dark,
                    accent,
                    ..Theme::default()
                };
                let differ = |one, two| {
                    let bright = |paint| brightness(theme.color(paint));
                    (bright(one) - bright(two)).abs()
                };
                assert!(differ(Paint::OnAccent, Paint::Accent) > 0.35);
                for below in [Paint::Window, Paint::Raised, Paint::Field] {
                    assert!(differ(Paint::Text, below) > 0.6);
                    for paint in [Paint::Dim, Paint::Keyword, Paint::Literal, Paint::Number] {
                        assert!(differ(paint, below) > 0.35, "{paint:?}");
                    }
                }
                assert!(differ(Paint::Text, Paint::Chosen) > 0.3);
            }
        }
    }

    #[test]
    fn colors_are_multiplied() {
        assert_eq!(multiplied(0x80ff_0000), 0x8080_0000);
        assert_eq!(mix(0x000000, 0xff8000, 0.5), 0x7f4000);
    }
}
