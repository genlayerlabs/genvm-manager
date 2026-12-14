Web :term:`Module`
------------------

Web Scraping Capabilities
~~~~~~~~~~~~~~~~~~~~~~~~~

-  HTML parsing and data extraction
-  JavaScript execution and dynamic content handling via webdriver

HTTP Request Handling
~~~~~~~~~~~~~~~~~~~~~

-  **Protocol Support**:

   -  HTTP/HTTPS request execution
   -  Custom header specification and management
   -  Authentication mechanism support via RFC9421
   -  Proxy and routing configuration

-  **Error Handling**:

   -  Network timeout and retry mechanisms
   -  HTTP error code interpretation
   -  Connection failure recovery

Security and Compliance
~~~~~~~~~~~~~~~~~~~~~~~

-  Whitelist top-level domain filtering
-  Whitelist port filtering
-  URL pattern matching and validation
-  Execution time limits and timeouts

Lua HTTP Redirects
~~~~~~~~~~~~~~~~~~

Ordinary Lua web requests enforce the port and TLD checks on each redirect,
including configured extra TLDs. DNS filtering still applies to each connection;
redirects to private IP literals and HTTPS-to-HTTP downgrades are rejected

Requests starting at an ``always_allow_hosts`` entry intentionally use the
unfiltered client for the whole redirect chain. The WebDriver sidecar connection
also uses the unfiltered client

Webdriver Egress
~~~~~~~~~~~~~~~~

Each Chromium instance uses a local SOCKS5 proxy for HTTP, HTTPS and WebSocket
connections. The proxy rejects a destination if any resolved address fails
the SSRF address filter, then connects to a validated numeric IP without
another DNS lookup. TLS and the original hostname remain end-to-end

Chromium has no direct proxy fallback or implicit loopback bypass. Direct
DNS resolution, QUIC and non-proxied WebRTC UDP are disabled. A temporary
browser profile sets the WebRTC IP handling policy and is removed after the
browser exits. Extra arguments in ``GVM_WEBDRIVER_CHROME_ARGS`` that override
the routing controls or select another profile are rejected at startup

Request interception also checks URLs before navigation and subresource
loads; the proxy enforces the address check at connection time, including
when DNS answers change after interception

Webdriver Authentication
~~~~~~~~~~~~~~~~~~~~~~~~

Off by default: without configuration the module sends no credentials and the
sidecar serves anyone who reaches its port

On the module side ``webdriver_token`` is sent as ``Authorization: Bearer <token>``
to every webdriver. The shipped config reads it from ``GENVM_WEBDRIVER_TOKEN``;
unset or empty sends nothing. A ``webdriver_host`` entry may be an object to use
another token for that sidecar, or none with ``token: ""``:

.. code-block:: yaml

   webdriver_token: ${ENV[GENVM_WEBDRIVER_TOKEN]}
   webdriver_host:
     - http://127.0.0.1:4444
     - url: https://webdriver.example.org
       token: ${ENV[FRIEND_WEBDRIVER_TOKEN]}

Over ``http://`` the token travels in cleartext; use ``https://`` for a sidecar
reached over a network you do not trust

The sidecar checks bearer tokens once any of these variables is non-empty:

1. ``GVM_WEBDRIVER_AUTH_TOKENS``: comma-separated client tokens, listed as
   ``env-0``, ``env-1``, … and fixed for the process lifetime
2. ``GVM_WEBDRIVER_ADMIN_TOKEN``: enables the admin API below
3. ``GVM_WEBDRIVER_AUTH_TOKENS_FILE``: where tokens added through the admin API
   persist, as SHA-256 digests. Without it they are kept in memory only and lost
   on restart. A missing file is an empty set; an unreadable or corrupt one
   stops the sidecar at startup

Once enabled:

1. ``/render`` and ``GET /log-level`` need a client token; a missing or unknown
   one gets ``401``
2. ``POST /log-level`` needs the admin token if one is set, a client token
   otherwise
3. ``/healthcheck`` needs no token for the probe page ``GVM_WEBDRIVER_HEALTHCHECK_URL``
   (default ``https://test-server.genlayer.com/static/genvm/hello.html``, which
   the image's own healthcheck requests), and a client token for any other
   ``url``
4. The admin token is accepted wherever a client token is

Admin API, with the admin token as bearer; it answers ``403`` when
``GVM_WEBDRIVER_ADMIN_TOKEN`` is unset:

1. ``PUT /tokens/<name>``, body is the token: adds it or replaces the one under
   that name. Names match ``[A-Za-z0-9._-]{1,64}`` and must not start with
   ``env-``; tokens are 32 or more printable ASCII characters without spaces,
   surrounding whitespace is ignored
2. ``DELETE /tokens/<name>``: ``404`` for an unknown name, ``409`` for an
   ``env-`` one
3. ``GET /tokens``: JSON list of ``{"name", "source"}``, ``source`` being
   ``env`` or ``file``; tokens are never returned

.. code-block:: bash

   curl -X PUT -H "Authorization: Bearer $ADMIN" --data-binary "$TOKEN" \
     http://127.0.0.1:4444/tokens/friend
