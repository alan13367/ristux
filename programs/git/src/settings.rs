//! Settings for commands that also work where no repository is.

use gix::bstr::{BStr, ByteSlice};

use crate::repository::Git;

/// The settings of a repository, or those of the user alone.
#[derive(Clone)]
pub struct Settings(gix::config::File);

impl Settings {
    pub fn of(git: &Git) -> Self {
        Self(git.repo.config_snapshot().plumbing().clone())
    }

    /// Those of the repository in this directory, if there is one.
    pub fn here() -> Self {
        if let Ok(git) = Git::open() {
            return Self::of(&git);
        }
        let mut file = gix::config::File::from_globals().unwrap_or_default();
        if let Ok(own) = gix::config::File::from_environment_overrides() {
            let _ = file.append(own);
        }
        Self(file)
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.0.string(name).map(|value| value.to_string())
    }

    pub fn all(&self, name: &str) -> Vec<String> {
        let found = self.0.strings(name).unwrap_or_default();
        found.iter().map(|value| value.to_string()).collect()
    }

    pub fn flag(&self, name: &str, default: bool) -> bool {
        self.0.boolean(name).ok().flatten().unwrap_or(default)
    }

    /// The values of a name in all sections such as `[credential "https://example.com"]`, with
    /// what is in the quotes.
    pub fn below(&self, section: &str, name: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for part in self.0.sections_by_name(section).into_iter().flatten() {
            let place = part
                .header()
                .subsection_name()
                .map_or(String::new(), BStr::to_string);
            for value in part.values(name) {
                found.push((place.clone(), value.to_str_lossy().into_owned()));
            }
        }
        found
    }

    /// An address after the changes that `url.<base>.insteadOf` asks for.
    pub fn address(&self, address: &str, is_for_push: bool) -> String {
        let find = |name: &str| {
            let known = self.below("url", name).into_iter();
            let fitting = known.filter(|(_, start)| address.starts_with(start.as_str()));
            fitting.max_by_key(|(_, start)| start.len())
        };
        let found = Some(())
            .filter(|()| is_for_push)
            .and_then(|()| find("pushInsteadOf"));
        match found.or_else(|| find("insteadOf")) {
            Some((base, start)) => format!("{base}{}", &address[start.len()..]),
            None => address.to_owned(),
        }
    }
}
