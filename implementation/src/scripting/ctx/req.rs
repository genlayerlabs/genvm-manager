use std::collections::BTreeMap;

use crate::common::ErrorKind;
use crate::common::MapUserError;
use crate::scripting::ModuleError;
use genvm_modules_interfaces::web as web_iface;
use serde::{Deserialize, Serialize};

fn default_none<T>() -> Option<T> {
    None
}

fn default_false() -> bool {
    false
}

/// NOTE: when changing fields, also update request in modules/install/lib/genvm-lua/lib-genvm.lua
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub method: web_iface::RequestMethod,
    pub url: url::Url,
    #[serde(serialize_with = "serialize_redacted_headers")]
    pub headers: BTreeMap<String, bytes::Bytes>,

    #[serde(default)]
    pub response_body_max_size: Option<usize>,

    #[serde(
        deserialize_with = "serde_bytes::deserialize",
        default = "default_none",
        serialize_with = "serialize_log_safe_body"
    )]
    pub body: Option<Vec<u8>>,
    #[serde(default = "default_false")]
    pub sign: bool,
    #[serde(default = "default_false")]
    pub json: bool,
    #[serde(default = "default_false")]
    pub error_on_status: bool,
    #[serde(default)]
    pub timeout: Option<crate::common::Timeout>,

    /// Send through the plain (non-filtering) client instead of the SSRF-guarded
    /// one. Set by the web module for hosts in `always_allow_hosts`.
    #[serde(default = "default_false")]
    pub unfiltered: bool,

    /// Set once `normalize_headers` has run. Lets `into_reqwest` normalize every
    /// request exactly once without re-stripping the `genlayer-*` headers the
    /// signing path legitimately adds after normalizing. Not part of the wire
    /// format.
    #[serde(skip)]
    pub headers_normalized: bool,
}

/// Credentials by name: `Authorization`, `X-Api-Key`, `X-Auth-Token` and the like
fn is_redacted(name: &str) -> bool {
    genvm_modules_interfaces::redact::is_secret_key(name)
}

/// Serialization is only for logs: a JSON body is redacted and an opaque one is
/// reduced to its size
fn serialize_log_safe_body<S: serde::Serializer>(
    body: &Option<Vec<u8>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::Serialize as _;

    body.as_deref()
        .map(genvm_modules_interfaces::redact::log_safe_body)
        .serialize(serializer)
}

struct LogSafeBody<'a>(&'a Option<Vec<u8>>);

impl std::fmt::Debug for LogSafeBody<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("body")
            .field(
                &self
                    .0
                    .as_deref()
                    .map(genvm_modules_interfaces::redact::log_safe_body),
            )
            .finish()
    }
}

/// Serialization is only for logs, which must not carry credentials
fn serialize_redacted_headers<S: serde::Serializer>(
    headers: &BTreeMap<String, bytes::Bytes>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap as _;

    let mut map = serializer.serialize_map(Some(headers.len()))?;
    for (k, v) in headers {
        if is_redacted(k) {
            map.serialize_entry(k, "<redacted>")?;
        } else {
            map.serialize_entry(k, v)?;
        }
    }
    map.end()
}

struct RedactedHeaders<'a>(&'a BTreeMap<String, bytes::Bytes>);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(k, v)| {
                let v: &dyn std::fmt::Debug = if is_redacted(k) { &"<redacted>" } else { v };
                (k, v)
            }))
            .finish()
    }
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("response_body_max_size", &self.response_body_max_size)
            .field("body", &LogSafeBody(&self.body))
            .field("sign", &self.sign)
            .field("json", &self.json)
            .field("error_on_status", &self.error_on_status)
            .field("timeout", &self.timeout)
            .field("unfiltered", &self.unfiltered)
            .field("headers_normalized", &self.headers_normalized)
            .finish()
    }
}

const DROP_HEADERS: &[&str] = &[
    "content-length",
    "host",
    "genlayer-node-address",
    "genlayer-tx-id",
    "genlayer-salt",
];

impl Request {
    pub fn normalize_headers(&mut self) {
        let mut old_headers = BTreeMap::new();
        std::mem::swap(&mut self.headers, &mut old_headers);

        for (k, v) in old_headers.into_iter() {
            let lower_k = k.to_lowercase();

            if DROP_HEADERS.contains(&lower_k.trim()) {
                continue;
            }

            if lower_k.starts_with("@") {
                continue;
            }

            self.headers.insert(lower_k, v);
        }

        self.headers_normalized = true;
    }

    pub fn into_reqwest(
        mut self,
        client: &reqwest::Client,
    ) -> Result<reqwest::RequestBuilder, ModuleError> {
        // Drop forbidden/forged headers (host, content-length, genlayer-*, @*)
        // on every request. The signing path normalizes earlier (before adding
        // the legitimate genlayer-* headers), so the flag keeps us from
        // stripping those back out here.
        if !self.headers_normalized {
            self.normalize_headers();
        }

        let method = match self.method {
            web_iface::RequestMethod::GET => reqwest::Method::GET,
            web_iface::RequestMethod::POST => reqwest::Method::POST,
            web_iface::RequestMethod::DELETE => reqwest::Method::DELETE,
            web_iface::RequestMethod::PUT => reqwest::Method::PUT,
            web_iface::RequestMethod::HEAD => reqwest::Method::HEAD,
            web_iface::RequestMethod::OPTIONS => reqwest::Method::OPTIONS,
            web_iface::RequestMethod::PATCH => reqwest::Method::PATCH,
        };

        let mut headers: reqwest::header::HeaderMap<reqwest::header::HeaderValue> =
            reqwest::header::HeaderMap::with_capacity(self.headers.len());
        for (k, v) in self.headers.into_iter() {
            let name: reqwest::header::HeaderName = k
                .as_bytes()
                .try_into()
                .map_user_error_module(ErrorKind::DESERIALIZING.to_string(), true)?;
            let data: &[u8] = v.as_ref();
            let mut value: reqwest::header::HeaderValue = data
                .try_into()
                .map_user_error_module("invalid header value", true)?;
            value.set_sensitive(is_redacted(name.as_str()));
            headers.insert(name, value);
        }

        let request = client.request(method, self.url.clone()).headers(headers);

        let request = if let Some(body) = self.body {
            request.body(body)
        } else {
            request
        };
        Ok(if let Some(timeout) = self.timeout {
            request.timeout(timeout.to_duration())
        } else {
            request
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn logged_request_has_no_credentials() {
        let request: super::Request = serde_json::from_value(serde_json::json!({
            "method": "GET",
            "url": "http://sidecar/render",
            "body": br#"{"access_token":"d-secret"}"#.to_vec(),
            "headers": {
                "Authorization": b"Bearer a-secret".to_vec(),
                "proxy-authorization": b"Basic b-secret".to_vec(),
                "X-Api-Key": b"c-secret".to_vec(),
                "AuthoriZation-Extra": b"e-secret".to_vec(),
                "Proxy-AuthoriZation": b"f-secret".to_vec(),
                "accept": b"text/plain".to_vec(),
            },
        }))
        .unwrap();

        // a non-redacted value serializes as a byte array, so check the values, not the text
        let serialized = serde_json::to_value(&request).unwrap();
        let headers = &serialized["headers"];
        assert_eq!(headers["Authorization"], "<redacted>", "{serialized}");
        assert_eq!(headers["proxy-authorization"], "<redacted>", "{serialized}");
        assert_eq!(headers["X-Api-Key"], "<redacted>", "{serialized}");
        assert_eq!(headers["AuthoriZation-Extra"], "<redacted>", "{serialized}");
        assert_eq!(headers["Proxy-AuthoriZation"], "<redacted>", "{serialized}");
        assert!(headers["accept"].is_array(), "{serialized}");

        assert!(!serialized.to_string().contains("d-secret"), "{serialized}");

        let debug = format!("{request:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(debug.contains("accept"), "{debug}");
    }
}
