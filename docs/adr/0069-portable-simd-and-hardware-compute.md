# ADR-0069: Portable SIMD and hardware compute support, kept deterministic and `unsafe`-free

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md invariants 1 and 2, ADR-0007 / ADR-0025 (Wasm sandbox and WIT), ADR-0013 (`unsafe` forbidden), ADR-0044 / ADR-0062 (replication and Merkle verification), ADR-0047 / ADR-0055 (system ABI), ADR-0060 / ADR-0067 (microVM tier), `architecture_docs_part4.md` Milestone 5

## Context

The proposal is to use data-parallel hardware (SIMD such as AVX2, AVX-512, NEON and SVE; NPUs; GPU compute; crypto accelerators) without giving up portability across architectures and execution tiers, or `unsafe_code = "forbid"`. It names four hot spots: BLAKE3 hashing for the Merkle DAG, numeric work in parallel `Computed` values, layout and coordinate math for the compositor, and local inference or signal processing. It proposes three layers: safe SIMD crates with runtime dispatch in the core, Wasm SIMD128 plus host functions that take slices for heavy work, and lazy FPU/SIMD context switching in the Milestone 5 kernel.

Checking the proposal against this repository changes its shape:

- **Hashing is SHA-256 everywhere, and it is persisted and replicated.** The Merkle index (ADR-0062), the VFS `content_hash` (also the `base_hash` the guest ABI carries, ADR-0066 and ADR-0068) and the state digests all use it. Replacing it with BLAKE3 is a data-format change, not an optimization. The `sha2` crate already selects SHA-NI and similar instructions at run time.
- **Replicated state must be bit-identical across architectures** (invariant 2, ADR-0044). SIMD can change float results through the order of a reduction, fused multiply-add, or lane count. A kernel that gives different bits on x86_64 and AArch64 would make replicas diverge.
- **Wasmtime enables relaxed SIMD by default**, and its documentation says some relaxed instructions may give different results on x86_64 and AArch64. Our engine (`WasmSandboxEngine::new`) configures neither SIMD nor relaxed SIMD, so today a guest module can use instructions that are not deterministic across hosts. This is an existing gap, independent of this proposal.
- **Host work is not metered by Wasm fuel.** A host function that hashes or multiplies a large slice runs for as long as it takes while the guest's fuel stays untouched. Delegation therefore needs its own accounting and a capability.
- **Intrinsics need `unsafe`.** `std::arch` calls and target-feature entry points cannot be written in our crates. The crates the proposal names (`wide`, `pulp`, `blake3`) contain `unsafe` internally. Our crates stay under `forbid`, but each is a supply-chain and audit decision.
- **Miri cannot check SIMD paths.** Under Miri, feature detection reports no vector extensions, so tests take the scalar path. A SIMD bug is invisible to the existing UB check.
- **Several claimed gains are unmeasured here.** `penumbra_scene` uses Taffy and no `glam`; a few thousand nodes of layout and hit-testing are microseconds. The 5-10x BLAKE3 figure is for large inputs, and our leaves are small.
- **microVM guests need no delegation.** Under KVM they run native code with the host's SIMD directly (ADR-0060). Slice delegation concerns only the Wasm tier.
- **Lazy FPU switching is a known vulnerability.** LazyFP (CVE-2018-3665) leaked SIMD register contents across processes. Linux moved to eager saves; `XSAVEC`/`XSAVES` skip state still in its initial state, which is what makes eager cheap with AVX-512.

## Decision (proposed)

### 1. Measure before adopting, and adopt in order of evidence

Each use needs a benchmark in the tree showing the gain on our inputs, with the scalar code kept as the reference. The expected order is:

1. Wasm determinism settings (section 4), which need no new dependency.
2. Numeric kernels over replicated or large `Computed` data, where lanes matter.
3. Merkle and content hashing (section 3), after measuring SHA-256 against BLAKE3 on real leaf and blob sizes.
4. Compositor math only if a profile shows it. No `glam` until then.

### 2. Safe SIMD in the core: a small kernel crate, never intrinsics

- A new crate (`penumbra_compute`, `forbid(unsafe_code)`, in the pure layer) holds the kernels: a plain scalar function as the definition of correct, and an accelerated implementation written with `wide` value types (`f32x8`, `u32x8`). `pulp` is added only where a measurement shows that the build's baseline (x86_64 SSE2) is too low and run-time selection of AVX2 or AVX-512 pays off.
- No code in our crates uses `std::arch`, `core::arch` or `#[target_feature]`.
- The detected feature set is reported in the sandbox status display, as tiers are, so nobody assumes a path that is not active.

### 3. Determinism contract

- **Integer and bitwise kernels** (hashing, counting, search, quantized INT8/INT4 products) may use any lane count: the result is exact.
- **Float kernels that feed replicated state** must give the same bits as the scalar reference on every dispatch path and architecture. That means a fixed reduction tree that does not depend on the lane count (the scalar reference uses the same tree), no fused multiply-add, and no use of SVE's variable vector length in the result. Kernels that cannot meet this are used only for non-replicated outputs (display, estimates), and are marked so in the type or name.
- **Differential tests** run every kernel on every available path and compare bits with the scalar reference, including odd lengths, NaN, infinities and denormals. CI runs the paths that the runner supports; the others are listed as uncovered rather than assumed.

### 4. Wasm tier

- Keep Wasm SIMD128 enabled (it is deterministic apart from NaN payloads).
- **Disable relaxed SIMD** in `WasmSandboxEngine` (`wasm_relaxed_simd(false)`), with a test that a module using a relaxed instruction is rejected. If it is ever needed, it is enabled together with `relaxed_simd_deterministic(true)`.
- Decide NaN canonicalization for sessions whose results enter replicated state, since it costs speed. Until decided, such results must not depend on NaN payloads.
- This section is independent of the rest and can be adopted alone, first.

### 5. Heavy kernels for Wasm guests: metered host functions

- Add a `compute` interface to the `penumbra:os` WIT world, using only structural types (ADR-0025). Calls take offsets and lengths into the guest's linear memory.
- The host reads and writes the slice in place with the existing bounds-checked pattern, with no copy. This is "zero-copy" in the sense that the guest is suspended and the host borrows its memory, not shared memory between processes.
- Each call needs a capability action (`compute.*`), enforces a maximum slice size, charges Wasm fuel in proportion to the work (so a guest's CPU budget covers host compute), and runs only kernels that satisfy section 3 when the result can reach replicated state.
- microVM guests do not use this: they run native SIMD themselves.

### 6. Hashing algorithm

- SHA-256 stays for every existing persisted or replicated hash. No format changes.
- BLAKE3 is adopted, if measurement justifies it, only as a **new, tagged algorithm** (a hash-algorithm identifier in new leaves and content ids, with both verifiable during migration), in its own ADR that covers the Merkle index and the VFS `base_hash` of the guest ABI.

### 7. System ABI

- `penumbra_sys_abi` stays `no_std` and dependency-free. Hosts with `std` use the safe `is_x86_feature_detected!` / `is_aarch64_feature_detected!` macros. A CPU-feature query is added to the ABI only when the Milestone 5 kernel needs one, since `std` is not there to detect.

### 8. Out of scope here

- **Crypto accelerators** (AES-NI, SHA-NI, PCLMUL): already used through the audited crates the project depends on. No hand-written SIMD crypto.
- **GPU compute** for guests: `wgpu` is already a dependency of the compositor, but exposing it to guests is a device-capability design of its own and needs a separate proposal.
- **NPUs**: there is no portable, safe Rust interface. Deferred.
- **Lazy FPU/SIMD switching** in the Milestone 5 kernel is **not adopted**. The kernel should save state eagerly with `XSAVEC`/`XSAVES` and skip components in their initial state, request AVX-512 and AMX use per thread, and clear vector state across capability domains. The kernel's `unsafe` and assembly are governed by their own ADR.

### Rejected alternatives

- **Replacing SHA-256 with BLAKE3 everywhere now.** It breaks every persisted and replicated hash and the guest ABI, for a gain not yet measured on our leaf sizes.
- **Hand-written intrinsics behind a platform crate.** It would put `unsafe` into project code (ADR-0013) for what audited crates already provide.
- **Letting float SIMD feed replicated state because x86_64 and AArch64 usually agree.** "Usually" is not enough for state that is compared by hash across nodes.
- **Passing raw pointers to a shared region for "zero-copy" across processes.** It needs `unsafe` shared mappings (ADR-0054) for no benefit when the guest is suspended during the call.
- **Lazy FPU switching.** Known to leak register contents and obsolete on modern CPUs.

## Consequences

**Positive**

- Parallel numeric work and hashing can use wide vectors without any `unsafe` in project code and without changing any persisted format.
- The determinism contract is explicit and tested, so a faster kernel cannot silently fork replicas.
- Closing the relaxed-SIMD gap in the Wasm engine is a small change with a clear test.

**Negative / open questions**

- Each new dependency (`wide`, `pulp`, `blake3`) contains `unsafe` and needs its own audit decision and ADR when adopted.
- Differential testing multiplies the test matrix. CI runners may not have AVX-512 or SVE, so those paths can go untested, and Miri does not cover any SIMD path.
- Fixed reduction trees cost some of the speed an unconstrained SIMD sum would have.
- The fuel cost of a host kernel is a calibration problem: too low lets guests overspend, too high makes the tier unusable.
- AVX-512 can lower clock speeds on some CPUs, and SVE's vector length varies by core, so "faster" depends on the machine and must be measured per target.
- The claimed speedups (BLAKE3 5-10x, compositor math) are not yet measured in this tree.
