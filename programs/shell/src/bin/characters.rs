//! `characters`: signs that no keyboard has. A click copies one.

use ristux_language::{later, tr, translate};
use ristux_shell::{
    complain,
    parts::{dim, entry, nothing, split},
};
use ristux_toolkit::{
    Element, Program, column, field, pixels, row, run, scroll, space, text,
    theme::Paint,
    window::{Options, Selection, Window},
};

/// Each sign with words to find it by. The name comes first.
const GROUPS: [(&str, &str, &[(&str, &str)]); 7] = [
    ("command", later!("Typography"), &[
        ("–", "en dash"), ("—", "em dash"), ("…", "ellipsis dots"), ("·", "middle dot"),
        ("•", "bullet"), ("‣", "triangle bullet"), ("„", "low double quote german"),
        ("“", "left double quote"), ("”", "right double quote"), ("‘", "left single quote"),
        ("’", "apostrophe right single quote"), ("‚", "low single quote"),
        ("«", "left guillemet quote"), ("»", "right guillemet quote"),
        ("‹", "left single guillemet"), ("›", "right single guillemet"), ("¿", "inverted question"),
        ("¡", "inverted exclamation"), ("§", "section paragraph"), ("¶", "pilcrow paragraph"),
        ("†", "dagger"), ("‡", "double dagger"), ("©", "copyright"), ("®", "registered"),
        ("™", "trademark"), ("№", "numero number"), ("ª", "feminine ordinal"),
        ("º", "masculine ordinal"), ("°", "degree"), ("′", "prime minutes feet"),
        ("″", "double prime seconds inches"), ("‰", "per mille"), ("¦", "broken bar"),
        ("\u{a0}", "no-break space"), ("\u{202f}", "narrow no-break space"),
        ("\u{ad}", "soft hyphen"),
    ]),
    ("arrow-right", later!("Arrows"), &[
        ("←", "left arrow"), ("→", "right arrow"), ("↑", "up arrow"), ("↓", "down arrow"),
        ("↔", "left right arrow"), ("↕", "up down arrow"), ("↖", "up left arrow"),
        ("↗", "up right arrow"), ("↘", "down right arrow"), ("↙", "down left arrow"),
        ("⇐", "left double arrow"), ("⇒", "right double arrow implies"), ("⇑", "up double arrow"),
        ("⇓", "down double arrow"), ("⇔", "double arrow equivalent"), ("↩", "return hook arrow"),
        ("↪", "hook arrow"), ("↵", "enter return"), ("↺", "anticlockwise undo"),
        ("↻", "clockwise redo"), ("⇥", "tab"), ("⇧", "shift"), ("⌘", "command"),
        ("⌥", "option alt"), ("⌃", "control"), ("⌫", "backspace delete"), ("⎋", "escape"),
        ("⏎", "return enter"),
    ]),
    ("calculator", later!("Mathematics"), &[
        ("±", "plus minus"), ("×", "times multiply"), ("÷", "divide"), ("−", "minus"),
        ("≈", "almost equal approximately"), ("≠", "not equal"), ("≤", "less or equal"),
        ("≥", "greater or equal"), ("≡", "identical"), ("∞", "infinity"), ("√", "square root"),
        ("∑", "sum"), ("∏", "product"), ("∫", "integral"), ("∂", "partial"), ("∆", "delta increment"),
        ("∇", "nabla"), ("∈", "element of"), ("∉", "not element of"), ("⊂", "subset"),
        ("⊃", "superset"), ("∪", "union"), ("∩", "intersection"), ("∅", "empty set"),
        ("∀", "for all"), ("∃", "exists"), ("¬", "not"), ("∧", "and"), ("∨", "or"),
        ("⊕", "xor circled plus"), ("∝", "proportional"), ("∠", "angle"), ("⊥", "perpendicular"),
        ("½", "half"), ("⅓", "third"), ("⅔", "two thirds"), ("¼", "quarter"),
        ("¾", "three quarters"), ("⅛", "eighth"), ("⁰", "superscript zero"), ("¹", "superscript one"),
        ("²", "superscript two square"), ("³", "superscript three cube"), ("⁴", "superscript four"),
        ("ⁿ", "superscript n"), ("₀", "subscript zero"), ("₁", "subscript one"),
        ("₂", "subscript two"), ("₃", "subscript three"),
    ]),
    ("languages", later!("Greek"), &[
        ("α", "alpha"), ("β", "beta"), ("γ", "gamma"), ("δ", "delta"), ("ε", "epsilon"),
        ("ζ", "zeta"), ("η", "eta"), ("θ", "theta"), ("ι", "iota"), ("κ", "kappa"),
        ("λ", "lambda"), ("μ", "mu micro"), ("ν", "nu"), ("ξ", "xi"), ("ο", "omicron"), ("π", "pi"),
        ("ρ", "rho"), ("σ", "sigma"), ("ς", "final sigma"), ("τ", "tau"), ("υ", "upsilon"),
        ("φ", "phi"), ("χ", "chi"), ("ψ", "psi"), ("ω", "omega"), ("Γ", "capital gamma"),
        ("Δ", "capital delta"), ("Θ", "capital theta"), ("Λ", "capital lambda"),
        ("Ξ", "capital xi"), ("Π", "capital pi"), ("Σ", "capital sigma"), ("Φ", "capital phi"),
        ("Ψ", "capital psi"), ("Ω", "capital omega ohm"),
    ]),
    ("globe", later!("Letters"), &[
        ("á", "a acute"), ("à", "a grave"), ("â", "a circumflex"), ("ä", "a umlaut"),
        ("ã", "a tilde"), ("å", "a ring"), ("ą", "a ogonek"), ("æ", "ae"), ("ç", "c cedilla"),
        ("ć", "c acute"), ("č", "c caron"), ("ð", "eth"), ("đ", "d stroke"), ("é", "e acute"),
        ("è", "e grave"), ("ê", "e circumflex"), ("ë", "e diaeresis"), ("ę", "e ogonek"),
        ("ğ", "g breve"), ("í", "i acute"), ("î", "i circumflex"), ("ï", "i diaeresis"),
        ("ı", "dotless i"), ("ł", "l stroke"), ("ñ", "n tilde"), ("ń", "n acute"), ("ó", "o acute"),
        ("ò", "o grave"), ("ô", "o circumflex"), ("ö", "o umlaut"), ("õ", "o tilde"),
        ("ø", "o stroke"), ("ő", "o double acute"), ("œ", "oe"), ("ř", "r caron"), ("ś", "s acute"),
        ("š", "s caron"), ("ş", "s cedilla"), ("ß", "sharp s"), ("ẞ", "capital sharp s"),
        ("þ", "thorn"), ("ú", "u acute"), ("ù", "u grave"), ("û", "u circumflex"),
        ("ü", "u umlaut"), ("ű", "u double acute"), ("ů", "u ring"), ("ý", "y acute"),
        ("ÿ", "y diaeresis"), ("ź", "z acute"), ("ż", "z dot"), ("ž", "z caron"),
    ]),
    ("star", later!("Money and signs"), &[
        ("€", "euro"), ("$", "dollar"), ("£", "pound"), ("¥", "yen yuan"), ("¢", "cent"),
        ("₩", "won"), ("₹", "rupee"), ("₽", "ruble"), ("₺", "lira"), ("₴", "hryvnia"),
        ("₿", "bitcoin"), ("₫", "dong"), ("₪", "shekel"), ("¤", "currency"), ("✓", "check"),
        ("✔", "heavy check"), ("✗", "cross ballot"), ("✘", "heavy cross"), ("★", "star filled"),
        ("☆", "star"), ("♥", "heart"), ("♦", "diamond"), ("♣", "club"), ("♠", "spade"),
        ("♪", "note music"), ("♫", "notes music"), ("☀", "sun"), ("☁", "cloud"),
        ("☂", "umbrella"), ("☎", "telephone"), ("⚠", "warning"), ("⚡", "lightning voltage"),
        ("☐", "box empty"), ("☑", "box checked"), ("■", "square filled"), ("□", "square"),
        ("●", "circle filled"), ("○", "circle"), ("▲", "triangle up"), ("▼", "triangle down"),
        ("◆", "diamond filled"), ("◇", "diamond empty"),
    ]),
    ("square-terminal", later!("Boxes"), &[
        ("─", "horizontal line"), ("│", "vertical line"), ("┌", "top left corner"),
        ("┐", "top right corner"), ("└", "bottom left corner"), ("┘", "bottom right corner"),
        ("├", "left tee"), ("┤", "right tee"), ("┬", "top tee"), ("┴", "bottom tee"),
        ("┼", "cross"), ("═", "double horizontal"), ("║", "double vertical"),
        ("╔", "double top left"), ("╗", "double top right"), ("╚", "double bottom left"),
        ("╝", "double bottom right"), ("╭", "round top left"), ("╮", "round top right"),
        ("╰", "round bottom left"), ("╯", "round bottom right"), ("█", "full block"),
        ("▉", "seven eighths block"), ("▌", "left half block"), ("▐", "right half block"),
        ("▀", "upper half block"), ("▄", "lower half block"), ("░", "light shade"),
        ("▒", "medium shade"), ("▓", "dark shade"),
    ]),
];

#[derive(Clone, Debug)]
enum Message {
    Show(usize),
    Search(String),
    Copy(&'static str, &'static str),
}

#[derive(Default)]
struct Characters {
    group: usize,
    search: String,
    /// What was copied last.
    copied: Option<(&'static str, &'static str)>,
}

/// `U+00E9`, for each letter.
fn numbers(sign: &str) -> String {
    let numbers = sign.chars().map(|letter| format!("U+{:04X}", u32::from(letter)));
    numbers.collect::<Vec<_>>().join(" ")
}

fn found(search: &str) -> Vec<(&'static str, &'static str)> {
    let words: Vec<String> = search.split_whitespace().map(str::to_lowercase).collect();
    let all = GROUPS.iter().flat_map(|(_, _, signs)| signs.iter().copied());
    let fits = |(sign, names): &(&str, &str)| {
        let number = numbers(sign).to_lowercase();
        words.iter().all(|word| names.contains(&**word) || number == *word || sign == word)
    };
    all.filter(fits).collect()
}

impl Program for Characters {
    type Message = Message;

    fn view(&self, (width, _): (i32, i32)) -> Element<Message> {
        const SIDE: i32 = 227;
        const CELL: i32 = 52;
        const GAP: i32 = 6;
        let is_search = !self.search.trim().is_empty();
        let groups = GROUPS.iter().enumerate().map(|(at, (sign, name, _))| {
            entry(sign, translate(name), !is_search && at == self.group, Message::Show(at))
        });
        let signs = match is_search {
            true => found(&self.search),
            false => GROUPS[self.group].2.to_vec(),
        };
        let columns = ((width - SIDE - 48 + GAP) / (CELL + GAP)).max(1) as usize;
        let rows = signs.chunks(columns).map(|signs| {
            row(signs.iter().map(|(sign, name)| {
                // Spaces would look like nothing at all.
                let shown = match *sign {
                    "\u{a0}" | "\u{202f}" => text("␣"),
                    "\u{ad}" => text("-"),
                    sign => text(sign),
                };
                let is_last = self.copied.is_some_and(|(copied, _)| copied == *sign);
                row([shown.text_size(24.0)])
                    .centered()
                    .size(CELL, CELL)
                    .radius(8)
                    .fill(if is_last { Paint::Chosen } else { Paint::Raised })
                    .border(if is_last { Paint::Accent } else { Paint::Border })
                    .label(*name)
                    .on_click(Message::Copy(sign, name))
            }))
            .gap(GAP)
        });
        let rows: Vec<_> = rows.collect();
        let table = match rows.is_empty() {
            true => nothing("search", tr!("Nothing found"), tr!("Try an English word, or U+00E9")),
            false => scroll(column(rows).gap(GAP)),
        };
        let below = match self.copied {
            Some((sign, name)) => tr!("Copied: {} ({}, {})", sign, name, numbers(sign)),
            None => tr!("A click copies a sign").into(),
        };
        let search = field(&*self.search, tr!("Search"), Message::Search).focused();
        let content = column([search, table, dim(below), space()]);
        split(groups, content.gap(14).fill_all().padding(18, 24))
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Show(group) => {
                self.group = group;
                self.search.clear();
            }
            Message::Search(search) => self.search = search,
            Message::Copy(sign, name) => {
                window.copy(Selection::Clipboard, sign);
                self.copied = Some((sign, name));
            }
        }
    }
}

fn main() {
    let result = run(Characters::default(), |desktop| {
        Window::new(&Options {
            title: tr!("Characters"),
            name: "characters",
            size: (pixels(desktop, 760), pixels(desktop, 520)),
            smallest: (pixels(desktop, 520), pixels(desktop, 360)),
        })
    });
    if let Err(error) = result {
        complain("characters", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_are_found() {
        let signs = |search: &str| found(search).iter().map(|(sign, _)| *sign).collect::<String>();
        assert_eq!(signs("euro"), "€");
        assert_eq!(signs("Left Arrow double"), "⇐");
        assert_eq!((signs("u+00f1"), signs("ñ")), ("ñ".into(), "ñ".into()));
        assert_eq!(signs("no such thing"), "");
        // None is there twice, and all have a name.
        let mut all: Vec<_> = GROUPS.iter().flat_map(|(_, _, signs)| signs.iter()).collect();
        let count = all.len();
        assert!(all.iter().all(|(_, name)| !name.is_empty()));
        all.sort_unstable();
        all.dedup_by_key(|(sign, _)| *sign);
        assert_eq!(all.len(), count);
    }
}
