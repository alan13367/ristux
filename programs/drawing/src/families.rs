//! Which fonts there are, and what they are called. The system has some, and everybody can put more
//! into `~/.local/share/fonts`.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

use swash::{Attributes, FontRef, StringId, Style as Slant};

use crate::text::{Font, Style};

#[derive(Clone, Debug)]
struct Member {
    path: PathBuf,
    weight: u16,
    is_italic: bool,
    /// It has all weights in one file.
    is_variable: bool,
}

#[derive(Clone, Debug)]
pub struct Family {
    pub name: String,
    /// All characters are as wide, so terminals can use it.
    pub is_mono: bool,
    members: Vec<Member>,
}

/// Where the fonts of the user are.
pub(crate) fn own_directory() -> Option<PathBuf> {
    let set = |name| env::var_os(name).filter(|value| !value.is_empty());
    let data = set("XDG_DATA_HOME").map(PathBuf::from);
    let data = data.or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/share")));
    Some(data?.join("fonts"))
}

/// All files with fonts there and one directory further, in the order of their names.
pub(crate) fn files(directory: &Path) -> Vec<PathBuf> {
    let list = |path: &Path| {
        let entries = fs::read_dir(path).into_iter().flatten().flatten();
        let mut paths: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
        paths.sort();
        paths
    };
    let is_font = |path: &PathBuf| {
        let ending = path.extension().and_then(|it| it.to_str());
        ending.is_some_and(|it| ["ttf", "otf", "ttc"].contains(&&*it.to_lowercase()))
    };
    let all = list(directory).into_iter().flat_map(|path| {
        let inside = list(&path);
        [path].into_iter().chain(inside)
    });
    all.filter(is_font).collect()
}

fn name(font: &FontRef) -> Option<String> {
    let names = font.localized_strings();
    let find = |id| {
        names
            .find_by_id(id, Some("en"))
            .or(names.find_by_id(id, None))
    };
    let name = find(StringId::TypographicFamily).or(find(StringId::Family))?;
    let name: String = name.chars().filter(|it| !it.is_control()).collect();
    (!name.is_empty()).then_some(name)
}

/// What somebody can choose, by its name. Pictures and the like are no fonts for that.
pub fn families(system: &Path) -> Vec<Family> {
    let mut all: BTreeMap<String, Family> = BTreeMap::new();
    let own = own_directory().map(|path| files(&path)).unwrap_or_default();
    for path in files(system).into_iter().chain(own) {
        let Some(font) = Font::read(&path) else {
            continue;
        };
        let font = font.get();
        let map = font.charmap();
        let Some(name) = name(&font).filter(|_| "aZ0".chars().all(|it| map.map(it) != 0)) else {
            continue;
        };
        let widths = font.glyph_metrics(&[]);
        let width = |character| widths.advance_width(map.map(character));
        let attributes = Attributes::from_font(&font);
        let member = Member {
            path,
            weight: attributes.weight().0,
            is_italic: attributes.style() != Slant::Normal,
            is_variable: attributes.has_weight_variation(),
        };
        let family = all.entry(name.clone()).or_insert(Family {
            name,
            is_mono: true,
            members: Vec::new(),
        });
        family.is_mono &= width('i') == width('W');
        family.members.push(member);
    }
    all.into_values().collect()
}

impl Family {
    /// The one that comes nearest to a style.
    pub(crate) fn font(&self, style: Style) -> Option<Font> {
        let (weight, is_italic) = match style {
            Style::Plain | Style::Mono => (400, false),
            Style::Strong => (600, false),
            Style::MonoBold => (700, false),
            Style::MonoItalic => (400, true),
            Style::MonoBoldItalic => (700, true),
        };
        let distance = |member: &&Member| {
            let of_weight = match member.is_variable {
                true => 0,
                false => member.weight.abs_diff(weight),
            };
            (member.is_italic != is_italic, of_weight)
        };
        let member = self.members.iter().min_by_key(distance)?;
        let mut font = Font::read(&member.path)?;
        font.weight = member.is_variable.then_some(f32::from(weight));
        Some(font)
    }
}
