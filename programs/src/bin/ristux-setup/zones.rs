//! The time zones that a user can choose.

use std::fs;

use ristux_programs::dates;

pub const DIRECTORY: &str = "/usr/share/zoneinfo";
/// The directories with places. The others have older names and rules without a place.
const REGIONS: [&str; 10] = [
    "Africa",
    "America",
    "Antarctica",
    "Arctic",
    "Asia",
    "Atlantic",
    "Australia",
    "Europe",
    "Indian",
    "Pacific",
];

/// Names such as `Europe/Madrid`, in order.
pub fn all() -> Vec<String> {
    let mut names = Vec::new();
    for region in REGIONS {
        add(region, &mut names);
    }
    names.sort_unstable();
    names.push("Etc/UTC".to_owned());
    names
}

/// Adds the zones below a directory. Some places are in one more, such as those in Argentina.
fn add(name: &str, names: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(format!("{DIRECTORY}/{name}")) else {
        return;
    };
    for entry in entries.flatten() {
        let below = format!("{name}/{}", entry.file_name().to_string_lossy());
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            add(&below, names);
        } else {
            names.push(below);
        }
    }
}

pub fn title(name: &str) -> String {
    name.replace('_', " ")
}

/// The zones with all words of a text in their names.
pub fn search<'a>(names: &'a [String], text: &str) -> impl Iterator<Item = &'a String> {
    let text = title(text).to_lowercase();
    names.iter().filter(move |name| {
        let name = title(name).to_lowercase();
        text.split_whitespace().all(|word| name.contains(word))
    })
}

/// What a clock shows there now.
pub fn time_in(zone: &str) -> String {
    // SAFETY: this program has no other threads that look at its variables.
    unsafe { std::env::set_var("TZ", zone) };
    let now = dates::now();
    let text = dates::format(b"%H:%M", now, &dates::parts(now, false));
    String::from_utf8_lossy(&text).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_all_words() {
        let names = ["America/New_York", "Europe/Madrid", "Europe/Malta"].map(str::to_owned);
        let found = |text| search(&names, text).cloned().collect::<Vec<_>>();
        assert_eq!(found("new york"), ["America/New_York"]);
        assert_eq!(found("NEW_Y"), ["America/New_York"]);
        assert_eq!(found("ma eu"), ["Europe/Madrid", "Europe/Malta"]);
        assert_eq!(found("").len(), 3);
        assert!(found("paris").is_empty());
    }
}
