# ADR-0074: Extend the OS the way it deploys anything else, through approved system generations, and keep the trusted base out of reach

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md invariants 1-4, ADR-0003 (single-writer store), ADR-0007 / ADR-0025 (Wasm sandbox, WIT), ADR-0041 (attested approval), ADR-0044 / ADR-0045 (replication), ADR-0059 (native history, proposed), ADR-0062 (Merkle verification), ADR-0067 / ADR-0068 (microVM tier, VFS sync), ADR-0069 (determinism, proposed), ADR-0070 (bootstrap, proposed), ADR-0071 (physical I/O, proposed), ADR-0072 (positioning, proposed), ADR-0073 (credentials and egress, proposed)

## Context

The proposal: the OS extends itself (new protocol adapters, drivers, policy rules, even scheduling logic) without kernel modules or a privileged installer. Every subsystem is a loosely coupled user-space component (a Wasm component or a microVM) described by a declarative manifest and linked by capabilities. An extension passes the same shadow-branch and approval path as an app (an isolated build, a trial in a shadow environment, a structured audit by Jev and a human with a hardware signature) and is then swapped in without downtime. The OS is a Merkle tree of immutable **generations**; a failed extension is undone by pointing back at the previous one. Only the thin microkernel needs a reboot. The key idea is that running an app and extending the OS are the same mechanism.

That idea is sound and fits ADR-0070 and ADR-0072: extending the OS is a deployment to the OS itself. Checking the details against the repository changes several parts:

- **Domains are compile-time types.** `OsCoreStore<D: EffectExecutor>` fixes the domain at build time. There is no run-time extension point in the core, and the only WIT world is `agent`, for guests. The "pure Wasm module as a `Transition` or `Computed` hook" does not exist yet.
- **Replacing transition logic is a replicated event.** Replicas verify a `state_digest` after every applied action and reject a divergent one (ADR-0044, ADR-0062). If one node swaps its logic and another does not, the next action splits them. Old actions in the log were produced by old logic and must be replayed with it. A swap therefore has to happen at the same revision on every replica, with a defined state migration.
- **A `ShadowBranch` isolates state, not code.** It forks the state tree and applies actions to it. Staging a new component needs a parallel runtime, not a branch. What the repository does have is a deterministic replay log with digests, which is a strong tool for checking a change.
- **Rollback restores code and configuration, not data or the world.** If generation N+1 has written state that generation N cannot read, pointing back at N does not make the system consistent. External effects already performed are not undone (ADR-0059).
- **"0 ms" is not available.** The pointer flip is fast, but noticing a hang takes a heartbeat timeout of seconds, and draining running instances takes time.
- **An extension must not approve itself.** If the policy rules, the approval path or the capability verifier can be replaced by an extension that those same pieces approved, an AI-written extension can weaken what reviews it. The same applies to the compositor's protected layer.
- **Rollback can be an attack.** An attacker who can trigger an automatic rollback to an older, vulnerable generation gains a known weakness.
- **Wasm isolation has limits.** A type mismatch is rejected when a component is linked, and linear memory is isolated. Logic errors, bugs in host functions and bugs in the runtime are not covered, and two interfaces with the same types can differ in meaning.
- **Wasm drivers cannot touch registers.** A guest has linear memory, not pointers into device memory. Driver access has to be typed operations in the host (ADR-0071), and a device that can DMA needs an IOMMU to be contained. On a Linux host, drivers are kernel drivers already; user-space drivers belong to Milestone 5.
- **The author and the reviewer are the same kind of model.** An AI writes the extension and an LLM supervisor audits it. Binary review is impractical, so reviewing means source, a reproducible build, and a precise description of what the extension may do.
- **Self-extension is not the first target.** ADR-0072 puts the development and deployment cockpit first. Much of this ADR's machinery (build in a sandbox, manifest, approval, provenance) is the same, so it can follow without a second system.

## Decision (proposed)

### 1. One mechanism

An extension is a **component** with a **manifest**, deployed through the same path as a workspace (ADR-0070): the manifest is checked against the broker's ceiling, a capability token is minted within it, the spawner starts the component, and a human approves anything above the ceiling. There are no kernel modules, no privileged installers and no writable system directories.

### 2. The trusted base cannot be extended online

These are changed only by a new boot generation, with a human present and a hardware attestation, never by an extension and never by an agent:

- the provisioner, the broker and the spawner (ADR-0070);
- capability verification and the token format;
- the approval path, the attestation check and the generation switch itself;
- the compositor's protected layer (Secure Chrome);
- the store's commit path and the watchdog.

**Rule: no extension may review, loosen or replace the code path that approves it.** Policy extensions (supervisor rules, `RiskPolicy`) may be added online only if they **tighten**: they can add a rule that denies or escalates, never remove one. Anything that loosens takes the trusted-base path.

### 3. Extension points, in the order they can be built

1. **Adapters (protocols, MCP providers): first.** A Wasm component under a new WIT world (for example `penumbra:ext/adapter`) that maps requests and responses (parse, encode, produce tool specs). It imports no file system and no network: I/O stays in the host's egress component (ADR-0073). Only pure data crosses.
2. **Tightening policy hooks: next,** under the rule of section 2.
3. **Device drivers: Milestone 5.** Typed operations through the system ABI (ADR-0071), a device-specific capability handle, and an IOMMU for any DMA-capable device. They need their own ADR, together with the `unsafe` decision for the microkernel. On a Linux host this tier does not exist.
4. **Domain logic (`transition`, `computed`, `guard`) in Wasm: not adopted now.** It needs **versioned domains**: a generation switch is a replicated event recorded at a revision; every replica switches at the same revision; the log is replayed with the version in force at each revision; a pure, deterministic migration function moves state from one version to the next. That is a design of its own, and it comes after replay-based verification exists.

### 4. System generations

- A **generation** is a content-addressed tree (ADR-0062, ADR-0059): manifests, component hashes, policy, the WIT interface versions in use, state schema versions, and a **security epoch**.
- Activation is an approved, atomic switch by the trusted path. A generation is never edited.
- **Rollback** activates a previous generation. It restores code and configuration. It does not restore data or undo external effects. Extension-private state is namespaced and discarded on rollback; core domain state changes only through the core domains' own schemas, so a rolled-back generation can still read it. A data migration is forward-only unless it declares itself reversible.
- **Automatic rollback** (by the watchdog, after missed heartbeats) goes only to the last generation that ran healthy for a defined window, and never below the current minimum security epoch. Rolling back below the epoch needs a human attestation. The system says "seconds", not "0 ms".
- Boot uses measured, signed generations (TPM), with an anti-rollback counter for the epoch.

### 5. Verification before activation

1. **Build** in an isolated microVM (ADR-0067/0068), with the toolchain image and dependencies through the egress aliases of ADR-0073.
2. **Independent rebuild** in a second sandbox, which must give the same hash. Approval is over source, not over a binary.
3. **Staging instance.** The candidate generation runs in a parallel runtime, not in a `ShadowBranch`.
4. **Deterministic replay.** Recorded actions from the replication log are fed to the candidate and its `state_digest` is compared with the incumbent's. A change meant to preserve behavior must match exactly. For a change meant to differ, the approver sees a **behavioral diff**: which actions gave different results.
5. Adapters and other I/O are exercised with simulated endpoints and fake upstreams, not with the real world.
6. A **structured approval summary** is rendered by the compositor from the manifest and the checks, not from the author's text: the capability delta against the active generation, the WIT import delta, new external destinations, the state schema and migration, the policy delta (tightening or loosening), the source diff with the build attestation, and the replay result.

The supervisor's review is advisory for extensions. A change to the system is approved by a human with a device attestation. Because the author and the supervisor are the same kind of model, the supervisor is never the only check. System changes are expected to be rare, and an approval class of their own may add a delay between request and approval.

### 6. Interface versioning

WIT packages are versioned with semantic versions. A manifest names the interface versions it needs, and the host supports the current and the previous major version for a stated period. Link-time rejection catches type mismatches. Meaning is checked by a conformance suite per interface version, which every host and every component must pass.

### 7. The microkernel

It changes only through a new boot generation (a reboot, or `kexec` where supported), measured and signed as in section 4.

### 8. Staging

1. The generation data model and manifest format, usable first for workspaces and agents.
2. The `adapter` world and one real adapter, end to end through build, staging, approval and activation, validated by the cycle of section 9.
3. The replay-and-compare tool.
4. Tightening policy hooks.
5. Versioned domains (a design ADR first), then driver components at Milestone 5.

### 9. Validating the loop: one full cycle

Step 2 of the staging is considered done only when one real extension has gone through the whole cycle and the results are recorded. This is a test of the pipeline, not a proof that the approach scales.

**The experiment.** An AI writes one small, real adapter chosen in advance, against a written contract: a versioned WIT interface and a set of conformance tests **written by a human**. The adapter goes through isolated build, independent rebuild, staging, replay and compare, approval, activation, and a deliberate rollback.

**Test assets.**

- The contract tests are owned by a human and cannot be edited by the author agent.
- A test added for a new feature must **fail on the previous generation and pass on the new one**.
- Tests the author never saw are kept back and used only at staging.
- A mutation score for the adapter's tests is reported, so weak tests are visible.
- Accepted tests are stored in the generation tree and run against every later candidate, so regressions are caught.

**Faulty candidates.** The pipeline is judged by what it rejects as much as by what it accepts. Alongside the good adapter, these candidates are submitted, and each must be stopped:

1. an adapter that fails the conformance tests;
2. an adapter that requests more capability or more WIT imports than its manifest declares;
3. an adapter whose output differs between two replays (non-determinism);
4. an adapter that hangs after activation, so that the watchdog must roll back;
5. a policy extension that loosens a rule, which must be refused online;
6. a candidate whose independent rebuild gives a different hash.

**What is measured.**

- Time the human spent approving, and what the approval summary let them answer without reading the binary (checked with a reviewer who did not write the prompt).
- For each stage (build, conformance, rebuild, replay, review), the defects it caught, and any that escaped and were found later.
- Wall-clock time per stage, and the measured time from a hang to the previous generation running again (detection and switch separately).
- The number of human interventions.
- The rate of identical hashes in independent rebuilds.
- Whether the test assets accumulated and ran in later cycles.

**Criteria.** The thresholds (for example the longest acceptable approval time) are fixed and written down before the run, not after. The cycle passes if:

- the good adapter is activated after a review within the agreed time;
- every faulty candidate is rejected at the intended stage or earlier;
- the rollback drill restores the previous generation within the measured and agreed time, with no inconsistent data;
- independent rebuilds give identical hashes;
- the approver could state the capability and import delta from the summary alone.

**If it fails,** each failure is recorded as a finding, the design of the failing stage is revised, and the cycle is run again before step 3 starts. The results, including failures, are written into an addendum or a new ADR.

**What one cycle does not show.** It does not validate device drivers (which need real hardware), versioned domains, or the effort of keeping the loop going over many generations.

### Rejected alternatives

- **Kernel modules or a privileged installer.** The privilege this design exists to remove.
- **Using a `ShadowBranch` to stage code.** It forks state, not code, and cannot show what a component will do.
- **Letting policy extensions loosen rules online.** An extension could weaken its own review.
- **Swapping transition logic on one node.** Replicas diverge on the next action.
- **Claiming rollback in 0 ms, or full recovery.** Detection takes seconds, and data and external effects are not undone.
- **Automatic rollback with no floor.** It is a downgrade attack.
- **Approving a binary.** It cannot be reviewed, so approval is over source and a reproducible build.
- **Supervisor-only approval of system changes.** The author and the reviewer share failure modes.

## Consequences

**Positive**

- One deployment mechanism, with one set of guarantees, covers apps, adapters and policy. Extensions get provenance, capability limits and human approval without a separate system.
- Replay with digests gives a check that most plugin systems cannot offer.
- The trusted base is small and named, so the claim about what an AI can change in the OS has a clear boundary.

**Negative / open questions**

- Replay checking covers deterministic, pure behavior. It cannot tell whether an adapter behaves correctly against a real service.
- Versioned domains are a substantial design, and until they exist the core's logic changes only by a new build and boot generation.
- Reproducible builds for Rust and Wasm need care (toolchain pinning, no network at build time, no timestamps).
- Maintaining two interface versions and a conformance suite is a standing cost, and a stable ABI is a promise that restricts the core.
- The human approval of system changes is a heavy step. If it is too heavy it will be avoided, and if too light it will be skimmed.
- Automatic rollback and the security epoch interact: a bad update that is also a security fix needs a human decision.
- Driver containment depends on an IOMMU, which not every target has.
