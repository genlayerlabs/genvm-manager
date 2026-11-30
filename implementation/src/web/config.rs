use serde::Serialize;
use serde_derive::Deserialize;

use crate::common;

fn default_json_null() -> serde_json::Value {
    serde_json::Value::Null
}

fn default_max_wait_after_loaded() -> common::Timeout {
    common::Timeout::from_secs(60)
}

pub(super) fn one_or_more_urls<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMore {
        One(String),
        More(Vec<String>),
    }

    match serde::Deserialize::deserialize(deserializer)? {
        OneOrMore::One(url) => Ok(vec![url]),
        OneOrMore::More(urls) if urls.is_empty() => {
            Err(serde::de::Error::invalid_length(0, &"at least one URL"))
        }
        OneOrMore::More(urls) => Ok(urls),
    }
}

/// NOTE: when changing fields, also update doc/schemas/default-config.json
#[derive(Serialize, Deserialize)]
pub struct Config {
    /// One URL or a list of them; `Render` retries a failed one once on the next
    #[serde(deserialize_with = "one_or_more_urls")]
    pub webdriver_host: Vec<String>,

    pub extra_tld: Vec<Box<str>>,
    pub always_allow_hosts: Vec<Box<str>>,

    #[serde(default = "default_json_null")]
    pub meta: serde_json::Value,

    /// Upper bound for `wait_after_loaded` requested by contracts. Values above
    /// this are clamped (with a warning) to prevent unbounded execution stalls.
    #[serde(default = "default_max_wait_after_loaded")]
    pub max_wait_after_loaded: common::Timeout,

    #[serde(flatten)]
    pub base: genvm_common::BaseConfig,

    #[serde(flatten)]
    pub mod_base: common::ModuleBaseConfig,
}
