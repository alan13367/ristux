//! What the windows of the desktop have in common, so that they look like each other.

use ristux_toolkit::{
    Align, Element, Length, column, icon, line, row, scroll, space, text,
    theme::Paint,
    title,
};

/// A line with a name on the left and something to change it on the right.
pub fn setting<M>(name: &str, comment: &str, control: Element<M>) -> Element<M> {
    let mut names = vec![text(name)];
    if !comment.is_empty() {
        names.push(dim(comment));
    }
    row([column(names).wide(), control])
        .gap(20)
        .wide()
        .padding(12, 16)
}

/// Such lines in one box.
pub fn group<M>(settings: impl IntoIterator<Item = Element<M>>) -> Element<M> {
    let mut parts = Vec::new();
    for setting in settings {
        if !parts.is_empty() {
            parts.push(line());
        }
        parts.push(setting);
    }
    column(parts)
        .wide()
        .radius(10)
        .fill(Paint::Raised)
        .border(Paint::Border)
}

/// A name and what it is.
pub fn fact<M>(name: &str, value: impl Into<String>) -> Element<M> {
    let value = text(value).paint(Paint::Dim).wrapped().along(Align::End);
    row([text(name).width(Length::Fixed(150)), value.wide()])
        .gap(16)
        .wide()
        .padding(9, 16)
}

/// Some values of which one is used.
pub fn choices<'a, M>(all: impl IntoIterator<Item = (&'a str, bool, M)>) -> Element<M> {
    let parts = all.into_iter().map(|(name, is_chosen, message)| {
        let part = row([text(name)])
            .height(Length::Fixed(28))
            .padding(0, 14)
            .radius(6)
            .on_click(message);
        if is_chosen {
            part.fill(Paint::Chosen)
        } else {
            part
        }
    });
    row(parts)
        .padding(3, 3)
        .gap(2)
        .radius(8)
        .fill(Paint::Field)
        .border(Paint::Border)
}

/// Smaller text that says more about something.
pub fn dim<M>(words: impl Into<String>) -> Element<M> {
    text(words).text_size(12.0).paint(Paint::Dim).wrapped()
}

/// What went wrong, above everything else.
pub fn problem<M>(words: impl Into<String>) -> Element<M> {
    let sign = icon("triangle-alert", 18).paint(Paint::Danger);
    row([sign, text(words).wrapped().wide()])
        .gap(12)
        .wide()
        .padding(10, 14)
        .radius(10)
        .border(Paint::Danger)
}

/// One of the things on the left of a window, whose contents are on the right.
pub fn entry<M>(picture: &str, name: &str, is_chosen: bool, message: M) -> Element<M> {
    let entry = row([icon(picture, 18), text(name).wide()])
        .gap(12)
        .wide()
        .height(Length::Fixed(36))
        .padding(0, 12)
        .radius(8)
        .on_click(message);
    if is_chosen {
        entry.fill(Paint::Chosen)
    } else {
        entry
    }
}

/// A window with entries on the left, and what belongs to the chosen one on the right.
pub fn split<M>(entries: impl IntoIterator<Item = Element<M>>, content: Element<M>) -> Element<M> {
    const WIDTH: Length = Length::Fixed(226);
    let entries = column(entries)
        .gap(2)
        .width(WIDTH)
        .height(Length::Fill)
        .padding(12, 10);
    row([scroll(entries).width(WIDTH), edge(), content]).fill_all()
}

/// A line from the top to the bottom.
pub fn edge<M>() -> Element<M> {
    space()
        .width(Length::Fixed(1))
        .height(Length::Fill)
        .fill(Paint::Border)
}

/// How much of something is used, from 0 to 1, in a bar of a width.
pub fn bar<M>(share: f32, width: i32, paint: Paint) -> Element<M> {
    const HEIGHT: i32 = 8;
    let share = if share.is_finite() { share.clamp(0.0, 1.0) } else { 0.0 };
    let used = (share * width as f32).round() as i32;
    // Something that is there can be seen.
    let used = if share > 0.0 { used.max(HEIGHT / 2) } else { 0 };
    row([space().size(used, HEIGHT).radius(HEIGHT / 2).fill(paint)])
        .size(width, HEIGHT)
        .radius(HEIGHT / 2)
        .fill(Paint::Field)
}

/// The same, which turns red when there is not much left.
pub fn fullness<M>(share: f32, width: i32) -> Element<M> {
    const NEARLY_FULL: f32 = 0.9;
    let paint = if share > NEARLY_FULL { Paint::Danger } else { Paint::Accent };
    bar(share, width, paint)
}

/// For a window that has nothing to show.
pub fn nothing<M>(picture: &str, name: &str, comment: &str) -> Element<M> {
    let sign = icon(picture, 48).paint(Paint::Dim);
    column([sign, title(name).text_size(18.0), dim(comment)])
        .gap(10)
        .centered()
        .fill_all()
        .padding(20, 40)
}

/// Bytes, as people write them.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let (mut value, mut unit) = (bytes as f64, 0);
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    match value {
        _ if unit == 0 => format!("{bytes} B"),
        ..9.95 => format!("{value:.1} {}", UNITS[unit]),
        _ => format!("{value:.0} {}", UNITS[unit]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_short() {
        for (bytes, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 KB"),
            (9_960, "10 KB"),
            (999_600, "1.0 MB"),
            (512_000_000_000, "512 GB"),
            (u64::MAX, "18447 PB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }
}
