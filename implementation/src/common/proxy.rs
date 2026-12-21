use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

use super::token::Token;

/// SOCKS5 proxy with remote DNS, `socks5h://host:port`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    host: String,
    port: u16,
}

#[derive(Debug, thiserror::Error)]
#[error("proxy must be `socks5h://host:port`, with the token set separately")]
pub struct InvalidUrl;

impl std::str::FromStr for Url {
    type Err = InvalidUrl;

    fn from_str(s: &str) -> Result<Self, InvalidUrl> {
        // `socks5://` would resolve names locally, past the proxy's address filter
        let authority = s.strip_prefix("socks5h://").ok_or(InvalidUrl)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        let (host, port) = authority.rsplit_once(':').ok_or(InvalidUrl)?;

        // `reqwest` silently connects directly when it cannot parse a proxy
        let ipv6 = host.strip_prefix('[').and_then(|x| x.strip_suffix(']'));
        let valid = match ipv6 {
            Some(ip) => ip.parse::<std::net::Ipv6Addr>().is_ok(),
            None => {
                !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            }
        };
        match port.parse() {
            Ok(port) if valid && port != 0 => Ok(Self {
                host: host.to_owned(),
                port,
            }),
            _ => Err(InvalidUrl),
        }
    }
}

impl std::fmt::Display for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "socks5h://{}:{}", self.host, self.port)
    }
}

const GREETING_TIMEOUT: Duration = Duration::from_secs(3);
/// Connections of a dead process close at about the same time, in any order
const CLOSING_GRACE: Duration = Duration::from_millis(250);

/// RFC 1929 wants a name; the proxy looks only at the password
const USERNAME: &str = "-";
/// The client sends the token and the destination name from one 262-byte buffer
const MAX_TOKEN_LEN: usize = 128;

/// A proxy with the token it takes as a password
#[derive(Clone, Debug)]
pub struct Endpoint {
    url: Url,
    token: Token,
}

#[derive(Debug, thiserror::Error)]
#[error("proxy token must be at most {MAX_TOKEN_LEN} characters")]
pub struct TokenTooLong;

impl Endpoint {
    pub fn new(url: Url, token: Token) -> Result<Self, TokenTooLong> {
        if token.get().is_some_and(|token| token.len() > MAX_TOKEN_LEN) {
            return Err(TokenTooLong);
        }
        Ok(Self { url, token })
    }

    /// Routes every connection of the client through this proxy
    pub(crate) fn apply(
        &self,
        builder: reqwest::ClientBuilder,
    ) -> reqwest::Result<reqwest::ClientBuilder> {
        let mut proxy = reqwest::Proxy::all(self.url.to_string())?;
        if let Some(token) = self.token.get() {
            // The client decodes `%XX` in it but encodes everything except `%`
            proxy = proxy.basic_auth(USERNAME, &token.replace('%', "%25"));
        }
        Ok(builder
            .proxy(proxy)
            // A reused tunnel may belong to a proxy that died before the `Witness`
            .pool_max_idle_per_host(0)
            .dns_resolver(Arc::new(ProxyOnlyResolver(self.url.host.clone()))))
    }

    /// Opens a connection that goes no further than the proxy itself
    pub async fn witness(&self) -> std::io::Result<Witness> {
        let host = self.url.host.trim_matches(['[', ']']);
        let mut last_err = None;
        for addr in tokio::net::lookup_host((host, self.url.port)).await? {
            match tokio::time::timeout(GREETING_TIMEOUT, self.greet(addr)).await {
                Ok(Ok(stream)) => return Ok(Witness(stream)),
                Ok(Err(err)) => last_err = Some(err),
                Err(_) => last_err = Some(std::io::ErrorKind::TimedOut.into()),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::ErrorKind::NotFound.into()))
    }

    async fn greet(&self, addr: std::net::SocketAddr) -> std::io::Result<TcpStream> {
        let mut stream = TcpStream::connect(addr).await?;
        let method = if self.token.get().is_some() { 2 } else { 0 };
        exchange(&mut stream, &[5, 1, method], [5, method]).await?;
        if let Some(token) = self.token.get() {
            let mut login = vec![1, USERNAME.len() as u8];
            login.extend(USERNAME.as_bytes());
            login.push(token.len() as u8);
            login.extend(token.as_bytes());
            exchange(&mut stream, &login, [1, 0]).await?;
        }
        Ok(stream)
    }
}

async fn exchange(stream: &mut TcpStream, send: &[u8], expect: [u8; 2]) -> std::io::Result<()> {
    stream.write_all(send).await?;
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).await?;
    if reply != expect {
        return Err(std::io::Error::other(format!(
            "proxy handshake: expected {expect:?}, got {reply:?}"
        )));
    }
    Ok(())
}

/// An idle connection to the proxy, open for as long as a request runs. It closes
/// along with the proxy, which a successor answering later cannot conceal
pub struct Witness(TcpStream);

impl Witness {
    pub async fn proxy_survived(mut self, proxy: &Endpoint) -> bool {
        let closed = tokio::time::timeout(CLOSING_GRACE, self.0.read(&mut [0])).await;
        closed.is_err() && proxy.witness().await.is_ok()
    }
}

/// Whether the environment sends HTTP or HTTPS requests to a SOCKS proxy
pub fn env_is_socks() -> bool {
    is_socks(|name| std::env::var(name).ok())
}

fn is_socks(env: impl Fn(&str) -> Option<String>) -> bool {
    // The client falls back to `ALL_PROXY` from an empty or malformed value too
    let scheme = |names: [&str; 2]| {
        let uri: axum::http::Uri = names.into_iter().find_map(&env)?.parse().ok()?;
        uri.authority()?;
        let scheme = uri.scheme_str().unwrap_or("http").to_ascii_lowercase();
        (scheme == "http" || scheme == "https" || scheme.starts_with("socks")).then_some(scheme)
    };
    [["HTTP_PROXY", "http_proxy"], ["HTTPS_PROXY", "https_proxy"]]
        .into_iter()
        .filter_map(|names| scheme(names).or_else(|| scheme(["ALL_PROXY", "all_proxy"])))
        .any(|scheme| scheme.starts_with("socks"))
}

/// With remote DNS only the proxy's own name is resolved here. Any other name
/// means the client is bypassing the proxy, hence its address filter
struct ProxyOnlyResolver(String);

#[derive(Debug, thiserror::Error)]
#[error("refusing to resolve {0} past the proxy")]
struct Bypass(String);

impl reqwest::dns::Resolve for ProxyOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allowed = name.as_str().eq_ignore_ascii_case(&self.0);
        Box::pin(async move {
            if !allowed {
                return Err(Bypass(name.as_str().to_owned()).into());
            }
            // Unfiltered: the proxy is usually internal
            let addrs: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Reads an optional proxy; an empty string means none
pub fn deserialize_optional<'de, D>(deserializer: D) -> Result<Option<Url>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let url: Option<String> = serde::Deserialize::deserialize(deserializer)?;
    url.filter(|url| !url.is_empty())
        .map(|url| url.parse().map_err(serde::de::Error::custom))
        .transpose()
}

/// Who is to blame for a request that failed at the proxy
#[derive(Debug, PartialEq, Eq)]
pub enum Fault {
    /// The proxy's address filter refused the destination
    Forbidden,
    /// The destination is unreachable or its name is not a valid one
    Destination,
    /// The proxy itself: unreachable, broken or misconfigured
    Proxy(String),
}

/// Classifies `err` if it comes from the SOCKS handshake.
///
/// The error type is private to `hyper-util`, so this goes by its message. An
/// unknown one counts as [`Fault::Proxy`], which never reaches a contract.
pub fn fault(err: &reqwest::Error) -> Option<Fault> {
    let mut source = std::error::Error::source(err);
    while let Some(err) = source {
        if let Some(reply) = err.to_string().strip_prefix("SOCKS error: ") {
            return Some(match reply {
                "connection not allowed" => Fault::Forbidden,
                "network unreachable"
                | "host unreachable"
                | "connection refused"
                | "ttl expired"
                | "host address is more than 255 characters" => Fault::Destination,
                // `Debug`: the message omits why the proxy was unreachable
                _ => Fault::Proxy(format!("{err:?}")),
            });
        }
        source = err.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_proxy_scheme_follows_the_precedence_of_the_client() {
        for (env, socks) in [
            (&[][..], false),
            (&[("ALL_PROXY", "socks5h://p:1")], true),
            (&[("all_proxy", "SOCKS5://p:1")], true),
            (&[("HTTPS_PROXY", "http://p:1")], false),
            (
                &[("HTTPS_PROXY", "http://p:1"), ("ALL_PROXY", "socks5://p:1")],
                true,
            ),
            (
                &[
                    ("http_proxy", "http://p:1"),
                    ("https_proxy", "http://p:1"),
                    ("ALL_PROXY", "socks5://p:1"),
                ],
                false,
            ),
            (&[("http_proxy", "socks4://p:1")], true),
            (&[("HTTP_PROXY", ""), ("http_proxy", "socks4://p:1")], false),
            (
                &[
                    ("HTTP_PROXY", ""),
                    ("http_proxy", "http://p:1"),
                    ("HTTPS_PROXY", "http://p:1"),
                    ("ALL_PROXY", "socks5h://p:1"),
                ],
                true,
            ),
        ] {
            let get = |name: &str| {
                let found = env.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| value.to_string())
            };
            assert_eq!(is_socks(get), socks, "{env:?}");
        }
    }
}
