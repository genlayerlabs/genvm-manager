use serde::Serialize;
use serde_derive::Deserialize;

use crate::common;

fn default_json_null() -> serde_json::Value {
    serde_json::Value::Null
}

fn default_max_wait_after_loaded() -> common::Timeout {
    common::Timeout::from_secs(60)
}

fn default_max_websocket_receive_timeout() -> common::Timeout {
    common::Timeout::from_secs(60)
}

/// Bearer token for a webdriver sidecar; empty means none. Never serialized or printed
#[derive(Default, Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    pub fn new(token: impl Into<String>) -> Result<Self, InvalidToken> {
        let token = token.into();
        if token.bytes().all(|b| b.is_ascii_graphic()) {
            Ok(Self(token))
        } else {
            Err(InvalidToken)
        }
    }

    pub fn get(&self) -> Option<&str> {
        (!self.0.is_empty()).then_some(self.0.as_str())
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Debug, thiserror::Error)]
#[error("webdriver token must consist of printable ASCII characters without spaces")]
pub struct InvalidToken;

impl<'de> serde::Deserialize<'de> for Token {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let token: String = serde::Deserialize::deserialize(deserializer)?;
        Self::new(token).map_err(serde::de::Error::custom)
    }
}

/// One webdriver sidecar. Serializes as its bare URL, so the token never reaches
/// the scripts' view of the config
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Webdriver {
    pub url: String,
    /// Overrides `webdriver_token` when set; an empty one disables it for this host
    pub token: Option<Token>,
}

impl Webdriver {
    pub fn token<'a>(&'a self, default: &'a Token) -> Option<&'a str> {
        self.token.as_ref().unwrap_or(default).get()
    }
}

impl From<String> for Webdriver {
    fn from(url: String) -> Self {
        Self { url, token: None }
    }
}

impl Serialize for Webdriver {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.url)
    }
}

impl<'de> serde::Deserialize<'de> for Webdriver {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Full {
            url: String,
            #[serde(default)]
            token: Option<Token>,
        }

        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Webdriver;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a URL or {url, token}")
            }

            fn visit_str<E: serde::de::Error>(self, url: &str) -> Result<Webdriver, E> {
                Ok(url.to_owned().into())
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Webdriver, A::Error> {
                let Full { url, token } = serde::Deserialize::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(Webdriver { url, token })
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

pub(super) fn one_or_more_hosts<'de, D>(deserializer: D) -> Result<Vec<Webdriver>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Not `untagged`: that would replace a host's own error with a generic one
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<Webdriver>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a webdriver or a non-empty list of them")
        }

        fn visit_str<E: serde::de::Error>(self, url: &str) -> Result<Self::Value, E> {
            Ok(vec![url.to_owned().into()])
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            let host =
                serde::Deserialize::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
            Ok(vec![host])
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut hosts = Vec::new();
            while let Some(host) = seq.next_element()? {
                hosts.push(host);
            }
            if hosts.is_empty() {
                return Err(serde::de::Error::invalid_length(0, &"at least one URL"));
            }
            Ok(hosts)
        }
    }

    deserializer.deserialize_any(Visitor)
}

/// NOTE: when changing fields, also update doc/schemas/default-config.json
#[derive(Serialize, Deserialize)]
pub struct Config {
    /// One webdriver or a list of them; `Render` retries a failed one once on the next
    #[serde(deserialize_with = "one_or_more_hosts")]
    pub webdriver_host: Vec<Webdriver>,

    /// Sent as `Authorization: Bearer` to every webdriver without its own token
    #[serde(default, skip_serializing)]
    pub webdriver_token: Token,

    pub extra_tld: Vec<Box<str>>,
    pub always_allow_hosts: Vec<Box<str>>,

    #[serde(default = "default_json_null")]
    pub meta: serde_json::Value,

    /// Upper bound for `wait_after_loaded` requested by contracts. Values above
    /// this are clamped (with a warning) to prevent unbounded execution stalls.
    #[serde(default = "default_max_wait_after_loaded")]
    pub max_wait_after_loaded: common::Timeout,

    /// Upper bound for one `WebSocketReceive`; longer waits are clamped
    #[serde(default = "default_max_websocket_receive_timeout")]
    pub max_websocket_receive_timeout: common::Timeout,

    #[serde(flatten)]
    pub base: genvm_common::BaseConfig,

    #[serde(flatten)]
    pub mod_base: common::ModuleBaseConfig,
}

#[cfg(test)]
#[path = "config_test.rs"]
mod tests;
