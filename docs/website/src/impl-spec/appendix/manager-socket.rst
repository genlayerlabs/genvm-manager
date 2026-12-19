Manager Socket Protocol
=======================

The manager exposes a long-lived WebSocket for driving executions; it is the
only way to start or cancel one and to subscribe to its events. Execution
summaries in ``/status``, retained artifacts and the admin endpoints are HTTP
routes listed in :doc:`manager-api`.

Clients connect by upgrading ``GET /ws`` on the manager's HTTP listener, so the
protocol is reachable wherever that listener is: over the unix socket when the
manager runs with ``--socket``, over TCP when it runs with ``--host``/``--port``.
There is no separate address to configure.

When ``GVM_MANAGER_AUTH_TOKEN`` is set and non-empty, include the bearer token
on each upgrade as described in :doc:`manager-api`. Authentication happens
before the upgrade and leaves the socket frames unchanged

.. toctree::
   :hidden:
   :maxdepth: 1

   manager-socket-consts

Framing
-------

Every protocol message is one **binary** WebSocket message; WebSocket already
delimits messages, so there is no length prefix. Header integers are
big-endian. Payloads are calldata-encoded (see
:external+executor:doc:`spec/04-contract-interface/01-calldata`).

::

   message    := method_id:u16_be request_id:u64_be payload
   payload    := calldata(value)

A message is therefore ``payload length + 10`` bytes. Note the byte order
differs from the executor host protocol, which is little-endian
(:doc:`host-loop`).

- ``request_id != 0``: a request. Exactly one reply message follows, with the
  same ``method_id`` and ``request_id`` echoed (or an ``error`` message with the
  ``request_id`` echoed).
- ``request_id == 0``: a notification; no reply. Only the manager sends
  notifications. A client message with ``request_id == 0`` is answered with an
  ``error`` (``bad_request_id``, ``request_id == 0``).

Request ids are chosen by the client and scoped to the connection; the manager
never initiates requests, so there is no id-space split.

Unknown method ids, undecodable payloads, messages shorter than the 10-byte
header, and text messages each produce an ``error`` message without closing the
connection.

A message larger than the manager's ``max_message_bytes`` is refused by the
WebSocket layer before the manager sees it. The cap is enforced while reading,
and reports as a read failure rather than a close handshake, so the connection
is **dropped without a close frame** -- a client observes an abnormal closure
(1006), not 1009, and no ``error`` payload is sent. Clients that page artifacts
within the documented chunk cap never approach the cap.

Requests and notifications are externally-tagged: a single-key map whose key
names the variant. Replies, including errors, are untagged maps.
The ``method_id`` header is authoritative for routing

Method ids
----------

Generated from ``crates/modules-interfaces/codegen/data/manager-api.json``
(Rust, Python and this page share one source).

The generated constants are rendered in :doc:`manager-socket-consts`; see
:ref:`gvm-def-enum-methods` for the method id enum. Directions and request
kinds are described in each method section below.

Connection hello
----------------

Immediately after accepting a connection the manager sends a ``hello``
notification::

   { "hello": { "boot_id": u64, "protocol_major": u32 } }

``boot_id`` is random, generated once per manager process start. GenVM ids
restart from 1 with the process, so the durable identity of a run is the pair
``(boot_id, genvm_id)``. Clients MUST remember the ``boot_id`` and pass it to
``attach``; a mismatch after a manager restart is surfaced as
``boot_id_mismatch`` instead of silently binding to an unrelated, reused id.

``run``
-------

Request payload: ``GenvmRunRequest`` in :doc:`manager-api`, plus:

- ``host_genvm_id`` (string, optional) -- client correlation token, echoed in
  events for this run. Also an idempotency key: a ``run`` repeated with the
  same token before the retention TTL expires returns the id already
  allocated for it instead of starting a second execution. A run that ended
  with ``failed_to_start`` holds its token too, so ``ack`` it before retrying
  with the same token.
- ``host_hello_data`` (array of bytes, optional, default ``[]``) -- indexed
  by host connection index; the executor writes entry *i* verbatim to host
  *i* on connect, before the first method byte (see :doc:`host-loop`). The
  manager rejects a non-empty entry for a host connection it owns itself
  (currently index 1, the ``consume_result`` socketpair).
- ``hook_cross_contract_calls`` (bool, optional, default ``false``) -- whether
  this host wants to be asked where a ``CallContract`` runs. When false the
  manager answers ``resolve_call_contract_executor`` itself with a null reply,
  so every call stays in-process and the host need not implement that method.
  When true the question is routed to host 0 and the host may send the caller
  across a major boundary (see :doc:`host-loop`). A nested run inherits the
  value from its parent.
- ``deadline`` (duration string, optional) -- when set, overrides
  ``max_execution_minutes`` as the strict deadline. The manager enforces it
  and pushes the terminal event; clients need no timeout timer of their own.
  Either way the deadline is capped at 24 hours: a longer one is silently
  shortened, not rejected. See `Duration strings`_.
- ``unsafe_overrides`` (map, optional) -- overrides that reach boundaries
  production traffic cannot. Each member states the ``debug_mode`` it needs;
  with debugging disabled none of them apply, so consensus traffic always runs
  the manifest-resolved version with the executor's own limits.

  - ``reroute_to`` (string, optional) -- run this version instead of the one
    ``selector`` resolves to. A plain string is an executor directory used as it
    stands; a ``re:`` prefix makes the rest a regular expression matched against
    manifest version keys, and the newest match wins. Honored from ``safe``.
  - ``initial_recursion`` (u32, optional) -- seeds the chain's recursion
    budget, replacing the executor's own ``VM_RECURSION``, so a boundary test
    need not spend one executor process per unit of budget. Honored from
    ``unsafe``.
  - ``allow_two_workers`` (bool, optional) -- overrides the manager config of
    the same name from ``unsafe``. The config defaults to true. In v0.3+, false
    makes deterministic execution await each submitted nondeterministic
    validation task before continuing; null keeps the configured value.
    The manager passes this in the execution input. v0.2 warns when false
    and keeps its existing scheduling. Nondeterministic calls remain allowed.

Response::

   { "genvm_id": u64 }

The id is allocated and returned immediately; validation, permit acquisition
and process spawn continue asynchronously and report through ``event``
notifications. The requesting connection is subscribed to the run's events
automatically.

A payload that fails to decode is answered with ``malformed_frame``. An
idempotent retry can receive ``unknown_id`` if the retained run is removed
concurrently before subscription. A decoded request that fails a check, such
as a non-empty ``host_hello_data[1]``, needing modules while they are stopped, or
an unknown ``network`` or none while the manager has no ``default_network``,
ends with ``failed_to_start``

``attach``
----------

::

   { "attach": { "boot_id": u64, "genvm_id": u64 } }

Subscribes the connection to the run's events and returns a snapshot -- the
most recent lifecycle event for the run, in the same shape as an ``event``
payload::

   { "snapshot": <event payload> }

Errors: ``boot_id_mismatch`` if ``boot_id`` is not the current process's;
``unknown_id`` if the run does not exist, was acked, or its retention TTL
expired. Disconnecting drops all of a connection's subscriptions; it does not
affect the run (see below).

``cancel``
----------

::

   { "cancel": { "genvm_id": u64 } }

Requests termination. Response is an empty map; the outcome is reported through
``event`` under the `Lifecycle guarantees`_. Cancelling a run still queued on
permits aborts it before spawn (no permit is consumed) and ends in ``finished``
with cause ``cancelled``

``ack``
-------

::

   { "ack": { "genvm_id": u64 } }

Releases the retained result and state for a finished run. Response is an
empty map. An ``ack`` before a terminal event or result is refused with
``not_finished`` and leaves the run fully usable. After ``ack`` (or after the
retention TTL expires), ``attach`` and ``get_artifact`` answer ``unknown_id``.
Reads before ``ack`` are non-destructive and repeatable from any number of
connections.

``get_artifact``
----------------

::

   { "get_artifact": { "genvm_id": u64, "field": str,
                       "offset": u64, "max_len": u32 } }

``field`` is one of ``stdout``, ``stderr``, ``genvm_log``. Response::

   { "total_len": u64, "data": bytes }

``data`` is at most ``min(max_len, chunk_cap)`` bytes starting at ``offset``
(``chunk_cap`` is a server constant, 256 KiB); clients page until
``offset + len(data) == total_len``. ``genvm_log`` is served as JSON Lines
(one structured record per line). Artifact replies are sent on the same
connection through a low-priority writer queue, so bulk transfers cannot
starve lifecycle events.

Artifacts are available only for retained ``finished`` runs. Queued, running,
and retained ``failed_to_start`` runs answer ``unknown_id`` even though they
remain attachable. An invalid ``field`` on a retained ``finished`` run answers
``malformed_frame``

The ``finished`` event carries each artifact's total size, so clients can skip
the calls entirely when the blobs are empty

``get_forks``
-------------

::

   { "get_forks": { "network": str, "timestamp": str,
                    "network_hash": bytes } }

Answers which forks ``network`` has active at ``timestamp``, exactly as a
``run`` with that ``network`` and ``message.transaction_timestamp`` resolves
them, and in the same format. The request needs no run, so it is
valid on any connection, including one that never sends ``run``. ``network``
is required: ``default_network`` does not apply. Response::

   { "forks": { <fork name>: bool } }

with every fork the network schedules, built-ins excluded.

``network_hash`` proves the client holds the manager's schedule for the
network: it is ``keccak256`` of the calldata encoding of the network's
``forks`` map from the chainforks file, each value the decoded JSON string of
the activation (``always``, ``never`` or the timestamp text, not normalized),
keys in calldata's bytewise order. Equivalent timestamps written differently hash differently.

Errors: ``unknown_network`` for a network the schedule does not have,
including the empty name; ``chainforks_mismatch`` when ``network_hash``
differs, with both hashes in hex in the message; ``malformed_frame`` for an
undecodable payload, an unparsable ``timestamp`` or a ``network_hash`` that is
not 32 bytes

``event`` notifications
-----------------------

Externally-tagged; every event carries ``genvm_id`` and, when the run was
started with one, ``host_genvm_id``. Variants:

``queued``
   The run is allocated but no executor process exists yet; startup validation
   (module locks) or permit acquisition may still be pending. Non-terminal.
   Mainly seen as the ``attach`` snapshot of
   a run that has not spawned. ``attach`` returns the current lifecycle state;
   later notifications follow the `Lifecycle guarantees`_. Intermediate states
   may be coalesced, so a fast run can go straight from ``queued`` to a terminal
   event ::

      { "queued": { "genvm_id": u64, "host_genvm_id": str? } }

``started``
   The executor process was spawned. ::

      { "started": { "genvm_id": u64, "host_genvm_id": str? } }

``failed_to_start``
   Terminal. The run never reached a spawned executor: request validation,
   version resolution, or the spawn itself failed. Permits are released. ::

      { "failed_to_start": { "genvm_id": u64, "host_genvm_id": str?,
                             "error": str } }

   An executor that *was* spawned and then died on its own -- rejecting its
   arguments, say -- reports ``finished`` with that exit code, not this event.
   The two are distinguished by whether a process was created, which the
   manager knows exactly; "started, then died immediately" is not a state it
   can observe without guessing, and a timer that guesses it would both tax
   every healthy run and still race a slow failure.

``finished``
   Terminal; retries can replay its notification (see `Lifecycle guarantees`_) ::

      { "finished": {
          "genvm_id": u64, "host_genvm_id": str?,
          "cause": str,            # exited | cancelled | deadline | shutdown
          "reason": str?,          # cgroup_oom_kill when the run's leaf cgroup recorded one
          "memory_peak_bytes": u64?,  # leaf cgroup's memory.peak, when the kernel has it
          "exit_code": i64?,       # null when killed before exit code known
          "consumed_result": bytes?,  # what the executor sent via consume_result
          "metrics": map,
          "finished_at": str,      # RFC3339
          "version_major": u32, "version_minor": u32,
          "artifact_sizes": { "stdout": u64, "stderr": u64,
                              "genvm_log": u64 } } }

   ``metrics`` is diagnostics, never consensus data ::

      { "llm": map?, "web": map?,   # manager modules, null when not run
        "executor": { "version": str, "report": map? }?,
        "nested_executors": [ { "genvm_id": u64, "version": str,
                                "report": map? } ] }

   ``report`` is what that executor sent via ``report_metrics``, opaque to the
   manager: its shape belongs to ``version``. ``executor`` is null when the
   top-level executor sent none, as v0.2 never does. Nested runs are listed in
   completion order. A v0.4 report, durations in microseconds and sizes in
   bytes ::

      { "vms": { "<det|nondet>/<spawn_kind>": {   # finished VMs only
            "count": u64, "cpu": u64, "busy": u64, "wall": u64,
            "wait": u64 } },   # busy includes blocking host I/O
        "concurrency": { "busy_any": u64, "busy_parallel": u64,
                         "max_parallel": u64 },   # VMs polled at once
        "allow_two_workers": bool,
        "nondet_queue": { "tasks": u64, "wait": u64 },
        "memory": { "limiter": u32, "wasm_memory": u64 }?,  # null before spawn
        "process": { "user_cpu": u64, "system_cpu": u64, "max_rss": u64,
                     "virtual_peak": u64? },   # null without /proc
        "supervisor": { "<det|nondet>": {   # wasm modules per mode
            "precompile_hits": u64, "compiled_modules": u64,
            "compilation_time": u64 } },
        "web_module": { "calls": u64, "time": u64 },
        "llm_module": { "calls": u64, "time": u64 },
        "hosts": [ { "time": u64 } ] }

   ``reason`` and ``memory_peak_bytes`` exist only for a run in a ``leaf``
   cgroup; a shared ``as_is`` cgroup cannot attribute its counters to 1 run. An
   attributed OOM kill drops ``consumed_result``. ``memory_peak_bytes`` is
   absent on kernels before 5.19. A top-level executor killed by a signal the
   manager did not send, an OOM kill in an ``as_is`` cgroup included, ends with
   cause ``exited``, a null ``exit_code`` and no ``reason``

   An internal manager failure after the spawn also ends in ``finished`` with
   a null ``exit_code``. Its cause is ``exited`` unless a termination cause was
   already recorded

For a top-level run, ``consumed_result`` is one outer ``ResultCode`` byte
followed by a calldata-encoded ``ReportedResult`` map. Before retaining it, the
manager checks that:

#. The outer byte is a known result code and agrees with the map's ``kind``
#. The map decodes completely
#. ``execution_hash`` and ``small_hash`` are each 32 bytes unless the result is
   ``InternalError``

An invalid report is refused without an acknowledgement and is not published
as ``consumed_result``. ``FatalVmError`` is also illegal at this boundary: a
debug manager asserts, while a release manager logs the executor violation and
rewrites both result-code locations to ``VmError`` before publication. Clients
therefore never receive a top-level ``FatalVmError``

The manager does not decode reported ``leader_public_data``. The bytes remain
opaque, executor-line-specific consensus proposals

.. _Lifecycle guarantees:

Lifecycle guarantees:

- Each run has 1 terminal state (``failed_to_start`` or ``finished``).
  Subscribed connections receive its notification while connected; retrying
  ``run`` with the same retained token can replay it. Manager shutdown may
  close connections before the terminal notification is delivered
- **Disconnect does not kill a run.** Runs terminate only via ``cancel``, the
  deadline, or manager shutdown. A client may disconnect, reconnect, and
  ``attach`` by ``(boot_id, genvm_id)`` to recover the state and result.
- Results are retained until ``ack`` or the retention TTL (manager
  configuration ``execution_retention``, a duration string, default ``5m``).

Duration strings
----------------

Every duration on this wire and in the manager configuration is a string:
a decimal number followed immediately by a unit, with no space.

============  ======================
Unit suffix   Meaning
============  ======================
``ms``        milliseconds
``s``         seconds
``m``         minutes
``h``         hours
============  ======================

Examples: ``"30s"``, ``"10.5m"``, ``"1h"``, ``"250ms"``. The fractional part
is optional and is resolved at millisecond granularity; a value that is not a
number followed by one of the units above is rejected as ``malformed_frame``
(or as a configuration error at startup).

A bare number is **not** accepted -- the unit is mandatory, so that a value
can never be silently misread as the wrong scale.

Error messages
--------------

``method_id = error``, ``request_id`` echoed from the failing request
(``0`` when no request id could be attributed)::

   { "code": u8, "message": str }

See :ref:`gvm-def-enum-errors` for the generated error code enum. Meanings:
``internal`` is a handler failure with a diagnostic message;
``malformed_frame`` is failed calldata decode, a bad payload shape, a message
shorter than the header, a non-binary message, or an invalid artifact field;
``unknown_method`` is a method id absent from the generated table or unavailable
to client requests (``hello``, ``event``, ``error``); ``unknown_id`` means the run
never existed, was acked, expired, or has no finished result for ``get_artifact``;
``boot_id_mismatch`` is ``attach`` across a
manager restart; ``bad_request_id`` is a client request with
``request_id == 0``; ``not_finished`` is ``ack`` before a terminal event
or result; ``unknown_network`` is ``get_forks`` for a network the schedule
lacks; and ``chainforks_mismatch`` is ``get_forks`` with a ``network_hash``
that differs from the manager's.

An oversized message has no error code: the connection is dropped, as described
under `Framing`_.

Scope note
----------

Multiple connections attaching to one run observe it through the *manager*
channel only. Host connection 0 -- the socket the executor dials and speaks
the host protocol on (:doc:`host-loop`) -- is owned by whichever address the
``run`` request supplied; attaching does not share it. ``host_hello_data`` is
the building block for future shared-host schemes.
