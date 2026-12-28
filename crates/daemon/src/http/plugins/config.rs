use std::collections::BTreeMap;
use std::path::Path;

use pij_store::plugins::Status;
use serde::Deserialize;

pub const HEALTH: &str = "repo-health";

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    pub enabled: Option<bool>,
    pub every_turns: Option<i64>,
    pub every: Option<String>,
    pub largest: Option<usize>,
    pub command: Option<Vec<String>>,
    pub watch: Option<Vec<String>>,
    pub on_event: Option<bool>,
    #[serde(skip)]
    pub sources: BTreeMap<&'static str, &'static str>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub plugin: BTreeMap<String, Plugin>,
    #[serde(skip)]
    pub errors: Vec<String>,
}

fn period(text: &str) -> Option<i64> {
    let (n, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
    let scale = match unit {
        "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    n.parse::<i64>().ok()?.checked_mul(scale).filter(|n| *n > 0)
}

impl Plugin {
    pub fn due(&self, status: &Status, now: i64) -> bool {
        if status.turns == 0 {
            return false;
        }
        self.every_turns.is_some_and(|n| n > 0 && status.turns >= n)
            || self
                .every
                .as_deref()
                .and_then(period)
                .is_some_and(|ms| now.saturating_sub(status.since_ms) >= ms)
    }

    fn merge(&mut self, other: Self, source: &'static str) {
        macro_rules! key {
            ($k:ident) => {
                if other.$k.is_some() {
                    self.$k = other.$k;
                    self.sources.insert(stringify!($k), source);
                }
            };
        }
        key!(enabled);
        key!(every_turns);
        key!(every);
        key!(largest);
        key!(command);
        key!(watch);
        key!(on_event);
    }
}

impl Config {
    pub fn read(state: &Path, repo: &Path) -> Self {
        let mut config = Self::default();
        config.plugin.entry(HEALTH.into()).or_default().merge(
            Plugin {
                enabled: Some(true),
                every_turns: Some(20),
                every: Some("30m".into()),
                largest: Some(3),
                ..Plugin::default()
            },
            "built-in",
        );
        for (source, path) in [
            ("machine", state.join("fyi-plugins.toml")),
            ("repo", repo.join(".pij/fyi-plugins.toml")),
        ] {
            let text = match super::read_file(&path) {
                Ok(bytes) => String::from_utf8(bytes).ok(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => None,
            };
            let layer = text.and_then(|s| toml::from_str::<Self>(&s).ok());
            if let Some(layer) = layer
                && layer.plugin.iter().all(|(name, p)| {
                    (1..=64).contains(&name.len())
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                        && !name.starts_with('-')
                        && p.every_turns.unwrap_or(0) >= 0
                        && p.every
                            .as_deref()
                            .is_none_or(|s| s == "off" || period(s).is_some())
                        && p.largest.unwrap_or(0) <= 10
                        && p.command.as_ref().is_none_or(|args| {
                            name != HEALTH && args.first().is_some_and(|s| s.starts_with("./"))
                        })
                        && p.watch
                            .as_ref()
                            .is_none_or(|args| args.first().is_some_and(|s| s.starts_with("./")))
                })
            {
                for (name, p) in layer.plugin {
                    config.plugin.entry(name).or_default().merge(p, source);
                }
            } else {
                config.errors.push(format!(
                    "invalid {source} fyi-plugins.toml; ignored that file"
                ));
            }
        }
        for p in config.plugin.values_mut() {
            if p.enabled.is_none() {
                p.enabled = Some(true);
                p.sources.insert("enabled", "built-in");
            }
        }
        config
    }
}
