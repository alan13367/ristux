//! Editing one line of text.

/// Where the cursor of a field is, and where a marked part starts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Cursor {
    pub at: usize,
    pub from: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Character,
    Word,
    All,
}

impl Cursor {
    pub fn end(text: &str) -> Self {
        Self {
            at: text.len(),
            from: text.len(),
        }
    }

    pub fn all(text: &str) -> Self {
        Self {
            at: text.len(),
            from: 0,
        }
    }

    /// Makes sure that both places are in the text, which the program may have changed.
    pub fn within(self, text: &str) -> Self {
        let fit = |place: usize| {
            let mut place = place.min(text.len());
            while !text.is_char_boundary(place) {
                place -= 1;
            }
            place
        };
        Self {
            at: fit(self.at),
            from: fit(self.from),
        }
    }

    pub fn marked(self) -> std::ops::Range<usize> {
        self.at.min(self.from)..self.at.max(self.from)
    }

    pub fn is_empty(self) -> bool {
        self.at == self.from
    }

    /// Moves the cursor, and marks what is between if `keeps` is set.
    pub fn go(&mut self, text: &str, is_forward: bool, step: Step, keeps: bool) {
        let marked = self.marked();
        self.at = if !keeps && !self.is_empty() && step == Step::Character {
            if is_forward { marked.end } else { marked.start }
        } else {
            next(text, self.at, is_forward, step)
        };
        if !keeps {
            self.from = self.at;
        }
    }

    /// Puts text in the place of what is marked.
    pub fn insert(&mut self, text: &mut String, new: &str) {
        let new: String = new.chars().filter(|it| !it.is_control()).collect();
        let marked = self.marked();
        text.replace_range(marked.clone(), &new);
        self.at = marked.start + new.len();
        self.from = self.at;
    }

    /// Deletes what is marked, or what the cursor would go over.
    pub fn delete(&mut self, text: &mut String, is_forward: bool, step: Step) {
        if self.is_empty() {
            self.from = next(text, self.at, is_forward, step);
        }
        self.insert(text, "");
    }

    /// Marks the word at a place.
    pub fn word(text: &str, at: usize) -> Self {
        let at = Self { at, from: at }.within(text).at;
        let is_same = |it: char| it.is_alphanumeric() || it == '_';
        let start = text[..at].trim_end_matches(is_same).len();
        let rest = text[at..].trim_start_matches(is_same).len();
        Self {
            at: text.len() - rest,
            from: start,
        }
    }
}

pub(crate) fn next(text: &str, at: usize, is_forward: bool, step: Step) -> usize {
    let (before, after) = text.split_at(at);
    let is_word = |it: char| it.is_alphanumeric() || it == '_';
    match (step, is_forward) {
        (Step::Character, true) => after.chars().next().map_or(at, |it| at + it.len_utf8()),
        (Step::Character, false) => before.chars().last().map_or(0, |it| at - it.len_utf8()),
        (Step::Word, true) => {
            let rest = after.trim_start_matches(is_word);
            text.len() - rest.trim_start_matches(|it| !is_word(it)).len()
        }
        (Step::Word, false) => {
            let rest = before.trim_end_matches(|it| !is_word(it));
            rest.trim_end_matches(is_word).len()
        }
        (Step::All, true) => text.len(),
        (Step::All, false) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_edited() {
        let mut text = String::from("one zwei");
        let mut cursor = Cursor::end(&text);
        cursor.go(&text, false, Step::Word, false);
        assert_eq!(cursor.at, 4);
        cursor.insert(&mut text, "ñ\n");
        assert_eq!(text, "one ñzwei");
        cursor.delete(&mut text, false, Step::Character);
        cursor.delete(&mut text, true, Step::Character);
        assert_eq!(text, "one wei");
        cursor.go(&text, true, Step::All, true);
        assert_eq!(&text[cursor.marked()], "wei");
        cursor.insert(&mut text, "drei");
        cursor.go(&text, false, Step::Character, true);
        cursor.go(&text, false, Step::Character, false);
        assert_eq!(cursor.at, 7);
        cursor.delete(&mut text, false, Step::Word);
        assert_eq!(text, "one i");
        cursor.delete(&mut text, false, Step::All);
        assert_eq!((text.as_str(), cursor.at), ("i", 0));
        cursor.delete(&mut text, false, Step::Character);
        assert_eq!(text, "i");
    }

    #[test]
    fn places_stay_in_the_text() {
        let cursor = Cursor { at: 2, from: 90 }.within("añb");
        assert_eq!(cursor, Cursor { at: 1, from: 4 });
        let word = Cursor::word("say hello there", 6);
        assert_eq!(word.marked(), 4..9);
        assert_eq!(Cursor::word("a  b", 2).marked(), 2..2);
    }
}
