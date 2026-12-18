Modified *Wasmtime* Runtime
~~~~~~~~~~~~~~~~~~~~~~~~~~~

GenVM is based on Wasmtime, the reference WebAssembly runtime, with
specific modifications for blockchain use:

-  **Deterministic Execution**: Modified for reproducible results across validators
-  **Resource Limits**: Integrated memory constraints
-  **Error fingerprinting**: Capturing VM state on errors
-  **Floating Point Handling**: Floating point operations ban in deterministic mode

Compiler Backends
~~~~~~~~~~~~~~~~~

Since v0.5 each :term:`sub-VM` runs all its modules on one of two Wasmtime
compilers, because a store holds modules of one engine only. The choice is made
after every runner the init actions reach is loaded and before any module is
instantiated:

#. every module, each ``LinkWasm`` and the ``StartWasm``, belongs to a runner
   listed in ``all.json``: *Cranelift*. Python contracts take this path, as
   their archive holds no WASM of its own
#. any other module, from a ``contract``, ``chain:`` or ``custom:`` runner, or a
   listed runner's hash missing from ``all.json``: *Winch* for the whole
   :term:`sub-VM`, listed runners included. Winch compiles in time and memory
   linear in the module, where Cranelift's SSA construction is not

Both backends, in both modes, accept exactly the proposals the specification
lists: every engine and the validator share one pinned feature set. Before
either compiler runs, a module is validated against it and each function's
value-stack slots are counted by the code both backends charge them with, so a
function over the limit fails validation identically on both.

Deterministic-mode results do not depend on the choice: the call-depth and
value-slot counters, the native-stack backstop and the deterministic-mode float
traps are shared code or checked equal on both. Non-deterministic mode may
differ in the NaN payloads float operations produce, including NaN lanes of a
``v128``: non-deterministic outputs are judged by the equivalence principle,
never compared bit for bit.

Winch runs on aarch64 and on x86_64 with AVX. Any other host runs every
:term:`sub-VM` on Cranelift; on a host that can run Winch, failing to create its
engines stops the executor.

``genvm precompile`` writes, for every runner listed in ``all.json``, a
Cranelift artifact per mode (``<hash>.det``, ``<hash>.non-det``) and, on a host
that runs Winch, a Winch artifact per mode next to it (``<hash>.winch-det``,
``<hash>.winch-non-det``). A :term:`sub-VM` loads the artifact of its own
backend and mode, only for runners listed in ``all.json``, and compiles at
runtime when it is missing or unreadable. ``precompile`` runs the same validation
first, so an artifact of the same executor build never admits a module a
runtime compile would reject; a loaded artifact is not validated again. Compiled
modules are cached in memory per backend. Each :term:`sub-VM` logs a
``wasm backend`` line naming its compiler.

``genvm run --force-winch`` and ``--force-cranelift``, accepted only with a
debug mode and not together, run every :term:`sub-VM` on one backend; the
integration suite runs every case under both and under the natural choice
against the same goldens.
