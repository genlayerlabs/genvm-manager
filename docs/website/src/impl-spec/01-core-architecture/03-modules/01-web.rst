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

Request Proxy
~~~~~~~~~~~~~

``proxy_url`` sends contract requests through a SOCKS5 proxy, for a node whose
module has no direct egress. Off by default:

.. code-block:: yaml

   proxy_url: socks5h://egress-proxy:1080

1. Only ``socks5h`` is accepted: the proxy resolves names. The module therefore
   does not see the addresses, and **the proxy must refuse the ones that are not
   globally routable**, connecting to the address it checked. URL, port, TLD and
   redirect checks stay in the module
2. Signing, when requested, happens before the proxy. TLS of ``https://`` requests is
   end-to-end; ``http://`` ones are readable by the proxy
3. Connections to the signer, the webdriver and ``always_allow_hosts`` do not use
   ``proxy_url``
4. ``proxy_token``, if not empty, is the password the module logs in with, under
   the name ``-``. It is at most 128 characters long. The longest host name that
   can be requested is 248 characters minus the length of the token, or 252 without
   one; a longer one, up to 255, counts as a proxy failure

A refusal by the proxy's ruleset is ``ADDRESS_FORBIDDEN``. An unreachable
destination is ``SENDING_REQUEST``, as without a proxy. When the proxy itself is
down, rejects the token or fails, nothing was observed, so the error is
``PROXY_UNAVAILABLE`` and fatal: the run ends as an internal error. Custom scripts
should keep it fatal, as the shipped one does

An interrupted request blames the proxy, not the destination, if the proxy went
down meanwhile. To tell, the module holds an idle connection to the proxy for the
length of each request, which closes along with it. The proxy must
therefore keep idle connections for over 300 seconds, the longest a request takes,
and be a single instance: a load balancer may send the 2 connections to different ones

The webdriver image provides such a proxy, with the same address filter as
`Webdriver Egress`_, on the port in ``GVM_WEBDRIVER_EGRESS_PROXY_PORT``; unset or
``0`` keeps it off. It takes the tokens of `Webdriver Authentication`_, and like the
rest of the sidecar serves anyone when none are configured, so set one:

.. code-block:: yaml

   # webdriver container
   GVM_WEBDRIVER_AUTH_TOKENS: ${GENVM_WEBDRIVER_TOKEN}
   GVM_WEBDRIVER_EGRESS_PROXY_PORT: 1080
   # genvm-module-web.yaml
   proxy_url: socks5h://webdriver-container:1080
   proxy_token: ${ENV[GENVM_WEBDRIVER_TOKEN]}

The shipped config reads both ``webdriver_token`` and ``proxy_token`` from
``GENVM_WEBDRIVER_TOKEN``; with somebody else's proxy, change the latter. The token
travels in cleartext, so keep the port on a network you trust

``HTTP_PROXY``, ``HTTPS_PROXY``, ``ALL_PROXY`` and ``NO_PROXY`` in the module's
environment apply by the scheme of the URL to connections that do not use
``proxy_url``: a host in ``NO_PROXY`` is reached directly. For contract requests an
HTTP proxy set this way bypasses the module's address filter, so prefer
``proxy_url``; if any of the variables in effect names a SOCKS proxy, contract
requests ignore them all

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
5. The `Request Proxy`_, if enabled, takes a client token as the SOCKS5 password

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
