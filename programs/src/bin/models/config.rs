//! What the service keeps: whom it can ask, who may use how much, and what was used.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use ristux_programs::{describe, models::DEFAULT};
use serde_json::{Value, json};

use crate::engine::SCHEME;

/// Only the service can read this.
pub const PLACE: &str = "/var/lib/models";
/// How many days the usage is kept.
const DAYS: usize = 31;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Api {
    OpenAi,
    Anthropic,
}

#[derive(Clone, Debug)]
pub struct Provider {
    /// Up to and with the version, such as `https://api.example.com/v1`.
    pub address: String,
    pub api: Api,
    pub key: Option<String>,
    /// How much a model on this computer looks at, in tokens.
    pub context: Option<u32>,
}

impl Provider {
    /// The file with the model, if it runs on this computer.
    pub fn file(&self) -> Option<&str> {
        self.address.strip_prefix(SCHEME)
    }

    pub fn is_same_file(&self, other: &Self) -> bool {
        (&self.address, self.context) == (&other.address, other.context)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub provider: String,
    /// As the provider calls it.
    pub id: String,
}

#[derive(Default)]
pub struct Config {
    pub providers: BTreeMap<String, Provider>,
    pub models: Vec<Model>,
    /// The place of the default model, as `PROVIDER/ID`.
    pub default: Option<String>,
    /// The most tokens for a user each day, by number. `DEFAULT` is for all others.
    pub budgets: BTreeMap<String, u64>,
}

impl Model {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

impl Api {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "openai" => Some(Self::OpenAi),
            "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
}

fn read(name: &str) -> Result<Value, String> {
    let place = Path::new(PLACE).join(name);
    match fs::read(&place) {
        Ok(text) => {
            serde_json::from_slice(&text).map_err(|err| format!("{}: {err}", place.display()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(err) => Err(format!("{}: {}", place.display(), describe(&err))),
    }
}

/// Replaces a file at once, so that there is always a whole one.
fn write(name: &str, value: &Value) -> Result<(), String> {
    let place = Path::new(PLACE).join(name);
    let new = place.with_extension("new");
    let write = || {
        let mut options = fs::OpenOptions::new();
        let mut file = options
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(format!("{value:#}\n").as_bytes())?;
        file.sync_all()?;
        fs::rename(&new, &place)
    };
    write().map_err(|err: io::Error| format!("{}: {}", place.display(), describe(&err)))
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

impl Config {
    pub fn load() -> Result<Self, String> {
        Ok(Self::from_json(&read("config.json")?))
    }

    pub fn save(&self) -> Result<(), String> {
        write("config.json", &self.to_json())
    }

    fn from_json(value: &Value) -> Self {
        let mut config = Self {
            default: text(&value["default"]),
            ..Self::default()
        };
        for (name, provider) in value["providers"].as_object().into_iter().flatten() {
            let api = provider["api"].as_str().and_then(Api::from_name);
            let Some(address) = text(&provider["address"]) else {
                continue;
            };
            let provider = Provider {
                address,
                api: api.unwrap_or(Api::OpenAi),
                key: text(&provider["key"]),
                context: provider["context"].as_u64().and_then(|n| n.try_into().ok()),
            };
            config.providers.insert(name.clone(), provider);
        }
        for model in value["models"].as_array().into_iter().flatten() {
            if let (Some(provider), Some(id)) = (text(&model["provider"]), text(&model["id"])) {
                config.models.push(Model { provider, id });
            }
        }
        for (user, tokens) in value["budgets"].as_object().into_iter().flatten() {
            if let Some(tokens) = tokens.as_u64() {
                config.budgets.insert(user.clone(), tokens);
            }
        }
        config
    }

    fn to_json(&self) -> Value {
        let providers: serde_json::Map<_, _> = self
            .providers
            .iter()
            .map(|(name, provider)| {
                let value = json!({
                    "address": provider.address,
                    "api": provider.api.name(),
                    "key": provider.key,
                    "context": provider.context,
                });
                (name.clone(), value)
            })
            .collect();
        let models: Vec<_> = self
            .models
            .iter()
            .map(|model| json!({"provider": model.provider, "id": model.id}))
            .collect();
        json!({
            "providers": providers,
            "models": models,
            "default": self.default,
            "budgets": self.budgets,
        })
    }

    /// Finds a model by its name, with or without that of its provider.
    pub fn find(&self, name: &str) -> Option<&Model> {
        if name == DEFAULT {
            let default = self.default.as_deref();
            let chosen = self
                .models
                .iter()
                .find(|model| Some(&*model.full_name()) == default);
            return chosen.or(self.models.first());
        }
        let full = self.models.iter().find(|model| model.full_name() == name);
        full.or_else(|| self.models.iter().find(|model| model.id == name))
    }

    /// The shortest name that means this model.
    pub fn short_name(&self, model: &Model) -> String {
        match self.find(&model.id) == Some(model) && model.id != DEFAULT {
            true => model.id.clone(),
            false => model.full_name(),
        }
    }

    pub fn budget(&self, user: u32) -> Option<u64> {
        let own = self.budgets.get(&user.to_string());
        own.or_else(|| self.budgets.get(DEFAULT)).copied()
    }
}

/// Requests, and tokens that went in and came out.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Count {
    pub requests: u64,
    pub input: u64,
    pub output: u64,
}

impl Count {
    pub const fn tokens(self) -> u64 {
        self.input.saturating_add(self.output)
    }

    pub const fn add(&mut self, other: Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
    }

    pub fn to_json(self) -> Value {
        json!({"requests": self.requests, "input": self.input, "output": self.output})
    }

    pub fn from_json(value: &Value) -> Self {
        let number = |name: &str| value[name].as_u64().unwrap_or(0);
        Self {
            requests: number("requests"),
            input: number("input"),
            output: number("output"),
        }
    }
}

/// By day, user, and model.
#[derive(Default)]
pub struct Usage(BTreeMap<String, BTreeMap<u32, BTreeMap<String, Count>>>);

impl Usage {
    pub fn load() -> Result<Self, String> {
        let mut usage = Self::default();
        for (day, users) in read("usage.json")?.as_object().into_iter().flatten() {
            for (user, models) in users.as_object().into_iter().flatten() {
                let Ok(user) = user.parse() else {
                    continue;
                };
                for (model, count) in models.as_object().into_iter().flatten() {
                    usage.add(day, user, model, Count::from_json(count));
                }
            }
        }
        Ok(usage)
    }

    pub fn save(&self) -> Result<(), String> {
        write("usage.json", &self.to_json(None))
    }

    pub fn add(&mut self, day: &str, user: u32, model: &str, count: Count) {
        let users = self.0.entry(day.to_owned()).or_default();
        let models = users.entry(user).or_default();
        models.entry(model.to_owned()).or_default().add(count);
        while self.0.len() > DAYS {
            self.0.pop_first();
        }
    }

    pub fn tokens(&self, day: &str, user: u32) -> u64 {
        let models = self.0.get(day).and_then(|users| users.get(&user));
        let counts = models.into_iter().flat_map(BTreeMap::values);
        counts.fold(0, |sum, count| sum.saturating_add(count.tokens()))
    }

    /// Of all users, or of one.
    pub fn to_json(&self, only: Option<u32>) -> Value {
        let mut days = serde_json::Map::new();
        for (day, users) in &self.0 {
            let mut found = serde_json::Map::new();
            for (user, models) in users
                .iter()
                .filter(|(user, _)| only.is_none_or(|only| only == **user))
            {
                let models = models
                    .iter()
                    .map(|(name, count)| (name.clone(), count.to_json()));
                found.insert(user.to_string(), Value::Object(models.collect()));
            }
            if !found.is_empty() {
                days.insert(day.clone(), Value::Object(found));
            }
        }
        Value::Object(days)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_models() {
        let config = Config::from_json(&json!({
            "providers": {"a": {"address": "http://a/v1", "key": "secret"}, "b": {"address": "http://b/v1", "api": "anthropic"}, "c": {"address": "file:/srv/c d.gguf", "context": 100}},
            "models": [{"provider": "a", "id": "x"}, {"provider": "b", "id": "x"}, {"provider": "b", "id": "org/y"}],
            "default": "b/org/y",
            "budgets": {"default": 100, "1000": 5},
        }));
        let name = |name| config.find(name).map(Model::full_name);
        assert_eq!(name("x").as_deref(), Some("a/x"));
        assert_eq!(name("b/x").as_deref(), Some("b/x"));
        assert_eq!(name(DEFAULT).as_deref(), Some("b/org/y"));
        assert_eq!(name("z"), None);
        let short: Vec<_> = config
            .models
            .iter()
            .map(|model| config.short_name(model))
            .collect();
        assert_eq!(short, ["x", "b/x", "org/y"]);
        assert_eq!(
            (config.budget(1000), config.budget(7)),
            (Some(5), Some(100))
        );
        assert_eq!(config.providers["b"].api, Api::Anthropic);
        assert_eq!(config.providers["a"].file(), None);
        assert_eq!(config.providers["c"].file(), Some("/srv/c d.gguf"));
        assert_eq!(config.providers["c"].context, Some(100));
        let again = Config::from_json(&config.to_json());
        assert_eq!(again.to_json(), config.to_json());
    }

    #[test]
    fn counts() {
        let mut usage = Usage::default();
        let count = Count {
            requests: 1,
            input: 10,
            output: 2,
        };
        usage.add("2026-01-01", 5, "m", count);
        usage.add("2026-01-01", 5, "m", count);
        usage.add("2026-01-01", 6, "n", count);
        assert_eq!(usage.tokens("2026-01-01", 5), 24);
        assert_eq!(usage.tokens("2026-01-02", 5), 0);
        let own = usage.to_json(Some(6));
        assert_eq!(
            own,
            json!({"2026-01-01": {"6": {"n": {"requests": 1, "input": 10, "output": 2}}}})
        );
    }
}
