//! `test`, and the questions that `[[ ]]` shares with it.

use std::os::unix::fs::{FileTypeExt, MetadataExt};

use ristux_programs::path;

use crate::{
    builtins::Item,
    state::{Run, SETTINGS, Shell, c_string, show},
    variables::Value,
};

pub fn compare_numbers(name: &str, left: i64, right: i64) -> bool {
    match name {
        "-eq" => left == right,
        "-ne" => left != right,
        "-lt" => left < right,
        "-le" => left <= right,
        "-gt" => left > right,
        _ => left >= right,
    }
}

pub fn compare_files(name: &str, left: &[u8], right: &[u8]) -> bool {
    let time = |name: &[u8]| {
        std::fs::metadata(path(name))
            .ok()
            .map(|meta| (meta.mtime(), meta.mtime_nsec()))
    };
    let identity = |name: &[u8]| {
        std::fs::metadata(path(name))
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    };
    match name {
        // A missing file is older than any other.
        "-nt" => time(left) > time(right),
        "-ot" => time(left) < time(right),
        _ => identity(left).is_some() && identity(left) == identity(right),
    }
}

const BINARY: [&str; 15] = [
    "=", "==", "!=", "<", ">", "-eq", "-ne", "-lt", "-le", "-gt", "-ge", "-nt", "-ot", "-ef", "=~",
];

impl Shell {
    pub fn test_unary(&mut self, letter: u8, text: &[u8]) -> Run<bool> {
        let file = || std::fs::metadata(path(text)).ok();
        let kind = |is_kind: fn(&std::fs::FileType) -> bool| {
            file().is_some_and(|meta| is_kind(&meta.file_type()))
        };
        let has_mode = |mode: u32| file().is_some_and(|meta| meta.mode() & mode != 0);
        let access = |mode: i32| {
            let name = c_string(text);
            // SAFETY: The name ends with a zero byte.
            unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), mode, libc::AT_EACCESS) == 0 }
        };
        Ok(match letter {
            b'z' => text.is_empty(),
            b'n' => !text.is_empty(),
            b'a' | b'e' => file().is_some(),
            b'f' => kind(std::fs::FileType::is_file),
            b'd' => kind(std::fs::FileType::is_dir),
            b'b' => kind(std::fs::FileType::is_block_device),
            b'c' => kind(std::fs::FileType::is_char_device),
            b'p' => kind(std::fs::FileType::is_fifo),
            b'S' => kind(std::fs::FileType::is_socket),
            b'h' | b'L' => std::fs::symlink_metadata(path(text))
                .is_ok_and(|meta| meta.file_type().is_symlink()),
            b's' => file().is_some_and(|meta| meta.len() > 0),
            b'r' => access(libc::R_OK),
            b'w' => access(libc::W_OK),
            b'x' => access(libc::X_OK),
            b'u' => has_mode(0o4000),
            b'g' => has_mode(0o2000),
            b'k' => has_mode(0o1000),
            // SAFETY: These calls have no conditions.
            b'O' => file().is_some_and(|meta| meta.uid() == unsafe { libc::geteuid() }),
            b'G' => file().is_some_and(|meta| meta.gid() == unsafe { libc::getegid() }),
            b'N' => file().is_some_and(|meta| meta.mtime() > meta.atime()),
            b't' => {
                let number = show(text).trim().parse::<i32>();
                // SAFETY: This call has no conditions.
                number.is_ok_and(|number| unsafe { libc::isatty(number) } == 1)
            }
            b'o' => SETTINGS
                .iter()
                .any(|entry| entry.1.as_bytes() == text && self.is(entry.0)),
            b'R' => self
                .variables
                .exact(&show(text))
                .is_some_and(|variable| variable.is_reference),
            b'v' => {
                if let Ok(number) = show(text).parse::<usize>() {
                    return Ok(number <= self.arguments.len());
                }
                match self.target(text)? {
                    None => false,
                    Some((name, None)) => self
                        .variable(&name)
                        .is_some_and(|variable| variable.text().is_some()),
                    Some((name, Some(index))) if matches!(index.as_slice(), b"@" | b"*") => self
                        .variable(&name)
                        .is_some_and(|variable| match &variable.value {
                            Value::List(list) => !list.is_empty(),
                            Value::Map(map) => map.len() > 0,
                            _ => true,
                        }),
                    Some((name, Some(index))) => {
                        let key = self
                            .key(&name, &index)
                            .map_err(|message| self.fail(&message))?;
                        self.element(&name, &key).is_some()
                    }
                }
            }
            _ => {
                let message = format!("-{}: unary operator expected", char::from(letter));
                return Err(self.fail(&message));
            }
        })
    }

    fn test_words(&mut self, words: &[Vec<u8>], at: &mut usize) -> Result<bool, String> {
        let mut result = self.test_all(words, at)?;
        while words.get(*at).is_some_and(|word| word == b"-o") {
            *at += 1;
            result |= self.test_all(words, at)?;
        }
        Ok(result)
    }

    fn test_all(&mut self, words: &[Vec<u8>], at: &mut usize) -> Result<bool, String> {
        let mut result = self.test_one(words, at)?;
        while words.get(*at).is_some_and(|word| word == b"-a") {
            *at += 1;
            result &= self.test_one(words, at)?;
        }
        Ok(result)
    }

    fn test_one(&mut self, words: &[Vec<u8>], at: &mut usize) -> Result<bool, String> {
        let rest = &words[(*at).min(words.len())..];
        let is_binary = |word: &Vec<u8>| BINARY.iter().any(|name| name.as_bytes() == word);
        match rest {
            [] => Err(String::from("argument expected")),
            [left, operator, right, ..] if is_binary(operator) => {
                *at += 3;
                self.test_binary(left, &show(operator), right)
            }
            [sign, _, ..] if sign == b"!" => {
                *at += 1;
                self.test_one(words, at).map(|result| !result)
            }
            [sign, _, ..] if sign == b"(" => {
                *at += 1;
                let result = self.test_words(words, at)?;
                if words.get(*at).is_none_or(|word| word != b")") {
                    return Err(String::from("`)' expected"));
                }
                *at += 1;
                Ok(result)
            }
            [operator, text, ..]
                if operator.len() == 2
                    && operator[0] == b'-'
                    && b"zneafdbcpShLsrwxugkOGNtoRv".contains(&operator[1]) =>
            {
                *at += 2;
                self.test_unary(operator[1], text)
                    .map_err(|_| String::new())
            }
            [operator, _] if operator.starts_with(b"-") => {
                Err(format!("{}: unary operator expected", show(operator)))
            }
            [word, ..] => {
                *at += 1;
                Ok(!word.is_empty())
            }
        }
    }

    fn test_binary(&mut self, left: &[u8], operator: &str, right: &[u8]) -> Result<bool, String> {
        Ok(match operator {
            "=" | "==" => left == right,
            "!=" => left != right,
            "<" => left < right,
            ">" => left > right,
            "-nt" | "-ot" | "-ef" => compare_files(operator, left, right),
            "=~" => return Err(String::from("=~: binary operator expected")),
            _ => {
                let number = |text: &[u8]| {
                    let number = show(text.trim_ascii()).parse::<i64>();
                    number.map_err(|_| format!("{}: integer expression expected", show(text)))
                };
                compare_numbers(operator, number(left)?, number(right)?)
            }
        })
    }
}

pub fn test(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let name = &words[0];
    let mut words = &words[1..];
    if name == b"[" {
        let Some((last, rest)) = words.split_last().filter(|(last, _)| *last == b"]") else {
            shell.error(name, "missing `]'");
            return Ok(2);
        };
        debug_assert_eq!(last, b"]");
        words = rest;
    }
    let result = match words {
        [] => Ok(false),
        [word] => Ok(!word.is_empty()),
        [sign, word] if sign == b"!" => Ok(word.is_empty()),
        // `-a` and `-o` between two words.
        [left, operator, right] if operator == b"-a" => Ok(!left.is_empty() && !right.is_empty()),
        [left, operator, right] if operator == b"-o" => Ok(!left.is_empty() || !right.is_empty()),
        [left, operator, _]
            if !left.starts_with(b"-")
                && left != b"!"
                && left != b"("
                && !BINARY.iter().any(|name| name.as_bytes() == operator) =>
        {
            Err(format!("{}: binary operator expected", show(operator)))
        }
        _ => {
            let mut at = 0;
            let result = shell.test_words(words, &mut at);
            match result {
                Ok(_) if at < words.len() && words.len() == 2 => {
                    Err(format!("{}: unary operator expected", show(&words[0])))
                }
                Ok(_) if at < words.len() => Err(String::from("too many arguments")),
                result => result,
            }
        }
    };
    match result {
        Ok(is_met) => Ok(i32::from(!is_met)),
        Err(message) => {
            if !message.is_empty() {
                shell.error(name, &message);
            }
            Ok(2)
        }
    }
}
