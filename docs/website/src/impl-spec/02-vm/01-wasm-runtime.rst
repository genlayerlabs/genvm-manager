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
   listed in ``all.json``: *Cranelift*, from the ``genvm precompile`` cache.
   Python contracts take this path, as their archive holds no WASM of its own
#. any other module, from a ``contract``, ``chain:`` or ``custom:`` runner, or a
   listed runner's hash missing from ``all.json``: *Winch* for the whole
   :term:`sub-VM`, listed runners included, compiled at runtime. Winch compiles
   in time and memory linear in the module, where Cranelift's SSA construction
   is not

Execution results do not depend on the choice: the call-depth and value-slot
counters, the native-stack backstop and the deterministic-mode float traps are
shared code or checked equal on both. Winch runs only on x86_64 with AVX and
AVX2; any other host runs every :term:`sub-VM` on Cranelift. Winch modules are
cached apart from Cranelift ones and never read precompiled artifacts. Each
:term:`sub-VM` logs a ``wasm backend`` line naming its compiler.

``genvm run --force-winch``, accepted only with a debug mode, runs every
:term:`sub-VM` on Winch; the integration suite uses it to check both backends
against the same goldens.
