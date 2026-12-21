use super::*;

use tokio::io::AsyncReadExt as _;

const SUCCEEDED: u8 = 0;

type Seen = (String, Vec<u8>);

/// The password the proxies take when offered one
const TOKEN: &str = "proxy%41:@/?#secret";

/// A SOCKS5 proxy answering every `CONNECT` with `reply`; on success it plays
/// the destination itself with the next of `responses`. Returns each requested
/// `host:port` along with what was sent through the tunnel
async fn serve_proxy(
    reply: u8,
    responses: Vec<&'static str>,
) -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<Seen>,
) {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let (seen, seen_rx) = tokio::sync::mpsc::unbounded_channel();

    tokio::spawn(async move {
        let responses = Arc::new(std::sync::Mutex::new(responses.into_iter()));
        while let Ok((client, _)) = server.accept().await {
            let (responses, seen) = (responses.clone(), seen.clone());
            tokio::spawn(async move {
                let next = || responses.lock().unwrap().next();
                // The witness leaves after the greeting
                if let Ok(connection) = serve_connection(client, reply, next).await {
                    let _ = seen.send(connection);
                }
            });
        }
    });

    (addr, seen_rx)
}

/// Accepts any client without a password, and one with a password if it is [`TOKEN`]
async fn greet(client: &mut tokio::net::TcpStream) -> std::io::Result<()> {
    let mut greeting = [0; 3];
    client.read_exact(&mut greeting).await?;
    client.write_all(&[5, greeting[2]]).await?;
    if greeting == [5, 1, 2] {
        let mut login = [0; 4 + TOKEN.len()];
        client.read_exact(&mut login).await?;
        let accepted =
            login[..4] == [1, 1, b'-', TOKEN.len() as u8] && &login[4..] == TOKEN.as_bytes();
        client.write_all(&[1, !accepted as u8]).await?;
        if !accepted {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

async fn serve_connection(
    mut client: tokio::net::TcpStream,
    reply: u8,
    next_response: impl Fn() -> Option<&'static str>,
) -> std::io::Result<Seen> {
    greet(&mut client).await?;

    let mut head = [0; 5];
    client.read_exact(&mut head).await?;
    assert_eq!(head[..4], [5, 1, 0, 3], "expected CONNECT to a host name");
    let mut host = vec![0; head[4] as usize];
    client.read_exact(&mut host).await?;
    let port = client.read_u16().await?;
    let target = format!("{}:{port}", String::from_utf8(host).unwrap());

    client
        .write_all(&[5, reply, 0, 1, 0, 0, 0, 0, 0, 0])
        .await?;

    let mut sent = Vec::new();
    if reply == SUCCEEDED && port == 443 {
        sent.resize(1024, 0);
        let read = client.read(&mut sent).await?;
        sent.truncate(read);
    } else if reply == SUCCEEDED {
        sent = common::tests::read_request_head(&mut client).await;
        let response = next_response().expect("unexpected request");
        client.write_all(response.as_bytes()).await?;
    }
    client.shutdown().await?;
    Ok((target, sent))
}

/// Accepts connections and answers `bytes` in place of a SOCKS5 greeting
async fn serve_garbage(bytes: &'static [u8]) -> std::net::SocketAddr {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = server.accept().await {
            let mut greeting = [0; 3];
            let _ = client.read_exact(&mut greeting).await;
            let _ = client.write_all(bytes).await;
            let _ = client.shutdown().await;
        }
    });
    addr
}

fn proxied_config(proxy: &str) -> config::Config {
    let mut config = test_config("http://127.0.0.1:1".to_owned());
    config.proxy_url = Some(format!("socks5h://{proxy}").parse().unwrap());
    config
}

/// Drives the production `Request` script
async fn request(config: config::Config, url: &str, sign: bool) -> anyhow::Result<Vec<u8>> {
    common::tests::setup();

    let config = sync::DArc::new(config);
    let user_vm = create_test_vm(&config).await;
    let sub_ctx = create_test_ctx(&config);
    let (_ctx, ctx_val) = user_vm.create_ctx(&sub_ctx)?;

    let payload = user_vm.vm.create_table()?;
    payload.set("method", "GET")?;
    payload.set("url", url)?;
    payload.set("headers", user_vm.vm.create_table()?)?;
    payload.set("sign", sign)?;

    let res: mlua::Value = user_vm
        .call_fn(&user_vm.data.request, (ctx_val, payload))
        .await?;
    let res: scripting::Response = user_vm.vm.from_value(res)?;
    Ok(res.body)
}

async fn request_err(config: config::Config, url: &str) -> ModuleError {
    let err = request(config, url, false)
        .await
        .expect_err("expected Request to fail");
    scripting::try_unwrap_any_err(err).expect("expected a module error")
}

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

#[tokio::test]
async fn request_goes_through_the_proxy_unresolved() {
    let (addr, mut seen) = serve_proxy(SUCCEEDED, vec![OK]).await;

    let body = request(
        proxied_config(&addr.to_string()),
        "http://no-such-host.example.com/page",
        false,
    )
    .await
    .unwrap();

    assert_eq!(body, b"ok");
    let (target, head) = seen.recv().await.unwrap();
    assert_eq!(target, "no-such-host.example.com:80");
    assert!(head.starts_with(b"GET /page HTTP/1.1\r\n"));
}

#[tokio::test]
async fn proxy_name_may_be_internal() {
    let (addr, _seen) = serve_proxy(SUCCEEDED, vec![OK]).await;

    let config = proxied_config(&format!("localhost:{}", addr.port()));

    assert_eq!(
        request(config, "http://example.com/", false).await.unwrap(),
        b"ok"
    );
}

#[tokio::test]
async fn https_is_tunnelled_end_to_end() {
    let (addr, mut seen) = serve_proxy(SUCCEEDED, vec![]).await;

    request_err(proxied_config(&addr.to_string()), "https://example.com/").await;

    let (target, sent) = seen.recv().await.unwrap();
    assert_eq!(target, "example.com:443");
    assert_eq!(sent[0], 0x16, "expected a TLS handshake record");
}

#[tokio::test]
async fn request_is_signed_before_the_proxy_and_the_signer_is_called_directly() {
    let (addr, mut seen) = serve_proxy(SUCCEEDED, vec![OK]).await;
    let signer = serve_sidecar("HTTP/1.1 200 OK\r\n", &[7; 64]).await;

    let mut config = proxied_config(&addr.to_string());
    config.mod_base.signer_url = Arc::from(format!("http://{signer}/sign"));
    request(config, "http://example.com/", true).await.unwrap();

    let (target, head) = seen.recv().await.unwrap();
    assert_eq!(target, "example.com:80");
    let head = String::from_utf8(head).unwrap().to_lowercase();
    assert!(head.contains("\r\nsignature: "), "{head}");
    assert!(head.contains("\r\nsignature-input: "), "{head}");
    assert!(
        seen.try_recv().is_err(),
        "the signer went through the proxy"
    );
}

#[tokio::test]
async fn redirects_stay_in_the_proxy_and_under_the_policy() {
    let (addr, mut seen) = serve_proxy(
        SUCCEEDED,
        vec![
            "HTTP/1.1 302 Found\r\nLocation: http://example.org/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ],
    )
    .await;

    let err = request_err(proxied_config(&addr.to_string()), "http://example.com/").await;

    assert_eq!(err.causes, ["ADDRESS_FORBIDDEN"]);
    assert!(!err.fatal);
    assert_eq!(seen.recv().await.unwrap().0, "example.com:80");
    assert_eq!(seen.recv().await.unwrap().0, "example.org:80");
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn always_allowed_hosts_skip_the_proxy() {
    let site = serve_sidecar("HTTP/1.1 200 OK\r\n", b"direct").await;
    let (addr, mut seen) = serve_proxy(SUCCEEDED, vec![]).await;

    let mut config = proxied_config(&addr.to_string());
    config.always_allow_hosts = vec!["127.0.0.1".into()];

    let body = request(config, &format!("http://{site}/"), false)
        .await
        .unwrap();
    assert_eq!(body, b"direct");
    assert!(seen.try_recv().is_err());
}

/// What the proxy says about the destination reads as it does without a proxy
#[tokio::test]
async fn destination_faults_reported_by_the_proxy_are_not_fatal() {
    for (reply, cause) in [
        (2, "ADDRESS_FORBIDDEN"),
        (3, "SENDING_REQUEST"),
        (4, "SENDING_REQUEST"),
        (5, "SENDING_REQUEST"),
        (6, "SENDING_REQUEST"),
    ] {
        let (addr, _seen) = serve_proxy(reply, vec![]).await;
        let err = request_err(proxied_config(&addr.to_string()), "https://example.com/").await;
        assert_eq!(err.causes, [cause], "reply {reply}");
        assert!(!err.fatal, "reply {reply}");
    }
}

/// Nothing was observed, so a validator must abstain rather than vote
#[tokio::test]
async fn proxy_faults_are_fatal() {
    let mut proxies = vec![
        ("down", sidecar_down().await),
        ("closes", serve_garbage(b"").await),
        ("not SOCKS5", serve_garbage(b"HTTP/1.1 400\r\n\r\n").await),
        ("wants a password", serve_garbage(&[5, 0xff]).await),
    ];
    for reply in [1, 7, 8] {
        proxies.push(("failure reply", serve_proxy(reply, vec![]).await.0));
    }

    for (what, addr) in proxies {
        let config = proxied_config(&addr.to_string());
        let err = request_err(config, "https://example.com/").await;
        assert_eq!(err.causes, ["PROXY_UNAVAILABLE"], "{what}");
        assert!(err.fatal, "{what}");
        assert!(err.ctx.contains_key("proxy_error"), "{what}");
    }
}

#[tokio::test]
async fn an_overlong_host_does_not_blame_the_proxy() {
    let (addr, _seen) = serve_proxy(SUCCEEDED, vec![]).await;
    let url = format!("http://{}example.com/", "a.".repeat(130));

    let err = request_err(proxied_config(&addr.to_string()), &url).await;

    assert_eq!(err.causes, ["SENDING_REQUEST"]);
    assert!(!err.fatal);
}

#[tokio::test]
async fn a_dropped_page_blames_a_live_proxy_for_nothing() {
    let truncated = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npart";
    let (addr, _seen) = serve_proxy(SUCCEEDED, vec![truncated]).await;

    let err = request_err(proxied_config(&addr.to_string()), "http://example.com/").await;

    assert_eq!(err.causes, ["READING_BODY"]);
    assert!(!err.fatal);
}

#[tokio::test]
async fn the_token_is_the_password() {
    let (addr, mut seen) = serve_proxy(SUCCEEDED, vec![OK]).await;
    let mut config = proxied_config(&addr.to_string());
    config.proxy_token = config::Token::new(TOKEN).unwrap();

    let body = request(config, "http://example.com/", false).await.unwrap();

    assert_eq!(body, b"ok");
    assert_eq!(seen.recv().await.unwrap().0, "example.com:80");
}

#[tokio::test]
async fn a_rejected_token_is_fatal_and_never_shown() {
    let (addr, mut seen) = serve_proxy(SUCCEEDED, vec![]).await;
    let mut config = proxied_config(&addr.to_string());
    config.proxy_token = config::Token::new("wrong-secret").unwrap();

    let err = request_err(config, "http://example.com/").await;

    assert_eq!(err.causes, ["PROXY_UNAVAILABLE"]);
    assert!(err.fatal);
    assert!(!format!("{err:?}").contains("wrong-secret"), "{err:?}");
    assert!(seen.try_recv().is_err());
}

/// The client cannot send it along with the longest token; other nodes could
#[tokio::test]
async fn a_host_that_does_not_fit_next_to_the_token_is_fatal() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = server.accept().await {
            tokio::spawn(async move {
                client.read_exact(&mut [0; 3]).await.unwrap();
                client.write_all(&[5, 2]).await.unwrap();
                client.read_exact(&mut [0; 4 + 128]).await.unwrap();
                client.write_all(&[1, 0]).await.unwrap();
                let _ = client.read(&mut [0]).await;
            });
        }
    });
    let mut config = proxied_config(&addr.to_string());
    config.proxy_token = config::Token::new("t".repeat(128)).unwrap();
    let url = format!("http://{}example.com/", "a.".repeat(60));

    let err = request_err(config, &url).await;

    assert_eq!(err.causes, ["PROXY_UNAVAILABLE"]);
    assert!(err.fatal);
}

const TRUNCATED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npart";

/// Serves the witness and then a page cut short, as if killed. A `successor`
/// takes over the address before the client can notice
async fn serve_dying_proxy(successor: bool) -> std::net::SocketAddr {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut witness, _) = server.accept().await.unwrap();
        greet(&mut witness).await.unwrap();
        let (mut client, _) = server.accept().await.unwrap();
        greet(&mut client).await.unwrap();
        client
            .read_exact(&mut [0; 7 + "example.com".len()])
            .await
            .unwrap();
        client
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        common::tests::read_request_head(&mut client).await;
        if !successor {
            std::mem::drop(server);
            client.write_all(TRUNCATED).await.unwrap();
            return;
        }
        client.write_all(TRUNCATED).await.unwrap();
        std::mem::drop((client, witness));
        while let Ok((mut client, _)) = server.accept().await {
            let _ = greet(&mut client).await;
        }
    });
    addr
}

#[tokio::test]
async fn a_proxy_dying_mid_page_is_fatal_even_if_restarted() {
    for successor in [false, true] {
        let addr = serve_dying_proxy(successor).await;

        let err = request_err(proxied_config(&addr.to_string()), "http://example.com/").await;

        assert_eq!(
            err.causes,
            ["PROXY_UNAVAILABLE", "READING_BODY"],
            "successor: {successor}"
        );
        assert!(err.fatal);
    }
}

/// Runs a request with a timeout of its own: the client's is minutes long
async fn request_err_soon(proxy: std::net::SocketAddr) -> ModuleError {
    common::tests::setup();
    let config = sync::DArc::new(proxied_config(&proxy.to_string()));
    let user_vm = create_test_vm(&config).await;
    let (_ctx, ctx_val) = user_vm.create_ctx(&create_test_ctx(&config)).unwrap();
    let request: mlua::Function = user_vm
        .vm
        .load(
            r#"function(ctx)
                return require("lib-genvm").rs.request(ctx, {
                    method = "GET", url = "http://example.com/", headers = {}, timeout = 0.2,
                })
            end"#,
        )
        .eval()
        .unwrap();

    let err = user_vm
        .call_fn::<mlua::Value>(&request, ctx_val)
        .await
        .unwrap_err();
    scripting::try_unwrap_any_err(err).unwrap()
}

#[tokio::test]
async fn a_silent_proxy_is_fatal() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let err = request_err_soon(server.local_addr().unwrap()).await;

    assert_eq!(err.causes, ["PROXY_UNAVAILABLE"]);
    assert!(err.fatal);
}

#[tokio::test]
async fn a_proxy_hanging_after_the_witness_is_fatal() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut witness, _) = server.accept().await.unwrap();
        greet(&mut witness).await.unwrap();
        std::future::pending::<()>().await;
        std::mem::drop(server);
    });

    let err = request_err_soon(addr).await;

    assert_eq!(err.causes, ["PROXY_UNAVAILABLE", "SENDING_REQUEST"]);
    assert!(err.fatal);
}

/// `reqwest` ignores a proxy it cannot parse; the client must not go direct then
#[tokio::test]
async fn names_are_never_resolved_past_the_proxy() {
    let site = serve_sidecar("HTTP/1.1 200 OK\r\n", b"internal").await;
    let url = "socks5h://proxy:1080".parse().unwrap();
    let proxy = common::proxy::Endpoint::new(url, Default::default()).unwrap();

    let client = proxy
        .apply(reqwest::Client::builder())
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();

    let err = client
        .get(format!("http://localhost:{}/", site.port()))
        .send()
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("Bypass"), "{err:?}");
}
