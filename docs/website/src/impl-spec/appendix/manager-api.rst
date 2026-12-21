Manager API
===========

The GenVM Manager exposes an HTTP server for administration (status, modules,
permits, log level, manifest, LLM checks, error descriptions, contract version
detection) and a framed socket for driving executions
(:doc:`manager-socket`), which is the only way to drive one.

Two endpoints below are tightly coupled with the runner manifest (the per-line
available-runners listing, generated from ``runners-versions.json``, published on
each executor line's docs sub-site):

- ``POST /contract/detect-version`` returns the public-ABI ``specified_major`` that the
  node MUST persist into the contract's root-slot ``major`` field (see
  :doc:`/impl-spec/02-vm/02-version-management` and
  :external+executor:doc:`spec/04-contract-interface/03-storage`).
- ``POST /manifest/reload`` re-reads the runner manifest from disk; until reload, runner
  versions added to the JSON are not visible to the manager.

Authentication
--------------

Set ``GVM_MANAGER_AUTH_TOKEN`` in the manager process before startup. Use a fresh
random token, for example 32 bytes encoded as hex. The token must contain only
visible ASCII characters without spaces. Restart the manager to rotate it

Send exactly 1 ``Authorization: Bearer <token>`` header on every HTTP request,
including health checks and the ``GET /ws`` upgrade, over TCP or Unix sockets.
Missing or invalid credentials return ``401`` with ``WWW-Authenticate: Bearer``.
The token grants full administration, including the ability to load module scripts.
Keep the listener on a trusted local transport

An unset or empty variable disables authentication for older clients.
In this mode, ``POST /module/start`` and ``POST /module/restart`` require
``config: null`` to load the installed configuration. A non-null configuration
returns ``403``, even if the request supplies an Authorization header

In either mode, ``POST /llm/check`` treats all provider fields as literals.
Resolve provider keys on the client before sending them. Installed module
configuration files still support environment variable expansion, except for
``GVM_MANAGER_AUTH_TOKEN``: the manager removes it from its environment at startup

Endpoints
---------

.. openapi:: manager-api.yaml

.. include:: manager-api.yaml
   :literal:
