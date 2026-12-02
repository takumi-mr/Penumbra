# ADR-0072: Position Penumbra as a trusted control plane for autonomous agents, starting with safe development and deployment for other systems

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md section 0 (invariants), ADR-0001 / ADR-0002 (capabilities, side-effect levels), ADR-0031 (L7 gateway), ADR-0041 (attested approval), ADR-0059 (native history and provenance, proposed), ADR-0060 / ADR-0067 / ADR-0068 (microVM tier and VFS sync), ADR-0061 (delegated approval, proposed), ADR-0063 (spatial compositor, proposed), ADR-0070 (bootstrap, proposed), ADR-0071 (physical I/O, proposed)

## Context

The design is secure and AI-native, but one question decides what the project is for: if the system itself is safe, what does that achieve? Software built for other operating systems still runs in their unsafe environments, so a secure new OS can look beside the point. Taken as a desktop for running apps, that objection is right.

The proposed answer: Penumbra is not the runtime for other systems' apps. It is a **control plane** that stands between untrusted intelligence (the agent) and untrusted worlds (other operating systems, the internet, production clouds, physical equipment). It keeps the human's keys, authority and clean state on its side, and lets agents work in disposable sandboxes with only task-scoped capability. It makes the final irreversible step (a push, a deploy, a payment) a structured, approved and attested decision, and it records verifiable provenance for what comes out. Four areas follow: a safe cockpit for working on unsafe targets, ephemeral generated software, long-running delegation, and provenance.

Checking this against the repository and against how the world works:

- **What exists.** Wasm and microVM sandboxes with host-held capabilities (ADR-0007, ADR-0067); capability attenuation; `ShadowBranch` isolation; approval with device attestation, with a development software signer (ADR-0041); structured diffs; a VFS that guests edit only through approved branches (ADR-0068); Merkle verification of state (ADR-0062); an L7 gateway that checks capability and argument limits (ADR-0031).
- **What does not yet exist for the cockpit use case.**
  - A microVM guest has no network. The gateway checks capabilities but does not hold credentials, so there is no path by which a guest can call a production API without being given the secret.
  - `git push` and deploy as approved effects (`git-export` is open in `TODO.md`).
  - A hardware-backed approver (`hal-tpm-signer` and remote approval signing are open).
  - Provenance is a proposal (ADR-0059). It is not emitted in a format an outside verifier reads.
  - The guest image holds one agent binary, with no toolchain.
  - `penumbrad` does not create the microVM tier, and the provisioner and broker (ADR-0070) are proposals.
- **Isolation alone is not unique.** Disposable virtual machines and compartmentalized desktops exist (Qubes OS is one), as do development containers and agent sandboxes. The new part would be that authority is a cryptographic capability checked on every action, that approval is over a structured diff with a hardware attestation, and that provenance follows from the same records. The claim should be about being enforced and verifiable, not about being the only way to separate things.
- **Where the protection lives depends on where Penumbra runs.** Run as a process on a general-purpose OS, it cannot hide that OS's own keys and cookies from an agent: they are in the same POSIX authority space. The cockpit claim holds only if the keys, the approver and the clean state really live on the Penumbra side (a separate machine, a VM with hardware token passthrough, or bare metal).
- **The guarantee is a bound, not the absence of mistakes.** A prompt-injected agent can still misuse what it was legitimately granted (send a message to the wrong allowed recipient). Jev is an LLM and is probabilistic (ADR-0061). What the design can promise is that the worst case is limited by the capability ceiling, and that irreversible steps pass through a human.
- **A sandbox protects the host, not the generated program's correctness.** Generated tools can be wrong or wasteful inside their limits. A claim that generated software cannot harm the system "at all" is stronger than the design supports.
- **Provenance claims need precision.** The current SLSA specification (v1.0) defines Build levels 1 to 3; "level 4" belongs to an earlier version. A level is claimed only for a build that meets its requirements: an isolated build platform, provenance signed by a key the build steps cannot reach, and a format verifiers accept (in-toto).
- **Physical safety is not certified** (ADR-0071). Hardware protection stays necessary.

## Decision (proposed)

### 1. The positioning

> Penumbra is a trusted control plane for autonomous agents. It keeps secrets, authority and the clean state on the human's side; runs agents and builds in disposable sandboxes with only task-scoped capability; turns every irreversible step into a structured, approved, attested decision; and records provenance that an outside party can verify.

Three promises, each testable (section 5):

1. **Secrets and authority stay out of the agent's environment.**
2. **The blast radius of anything an agent does is bounded by its capability, and visible as a structured diff before it takes effect.**
3. **Results carry verifiable provenance.**

### 2. What it does not claim

- It does not make target systems safe at run time. Software built for another OS runs there with that OS's weaknesses. Its value is that the agent's work, the review and the release are governed.
- It does not remove mistakes inside granted scope, and it does not make an LLM supervisor reliable.
- It is not a general desktop replacement, and it does not protect against compromised hardware or firmware beyond attestation.
- It does not certify physical safety.

### 3. Deployment tiers, and what each can claim

Each claim in documentation names the tier it holds in.

- **Hosted**, as a process on another OS: sandboxing of agents and structured approval inside Penumbra. Keys and files of the host stay exposed unless the user keeps them out of the host.
- **Appliance**, in a separate VM or machine with the approving device passed through or attached: the keys, the approver and the clean state are on the Penumbra side. This is the minimum for the cockpit promise.
- **Bare metal** (PID 1 image, then the microkernel): the full model, with the provisioner of ADR-0070.

### 4. First target and order

The first target is **agentic development and deployment for other systems** (the cockpit). It is closest to what exists and gives the others their base. Order of priority:

1. Development and deployment cockpit.
2. Ephemeral, generated software (UI and tools in sandboxes).
3. Long-running delegation of API, cloud and business operations.
4. Physical equipment (ADR-0071).

Work on the compositor (ADR-0063) and physical I/O stays valid but is scheduled by what the first target needs.

### 5. Acceptance scenarios

The positioning is adopted only if these can be built and pass. Each is an automated test or a documented, repeatable demonstration.

1. **No exfiltration.** A fully prompt-injected agent, working on an untrusted repository with network reachable only through the L7 gateway, cannot read or send any credential or any file outside its workspace. A red-team suite exercises it.
2. **Credentials never enter the sandbox.** A production credential is held by the gateway and applied to allowed calls (method and argument limits, after approval). Neither the guest's memory nor its disks ever contain it.
3. **Gated release.** A push or deploy from an agent session happens only after approval of a structured diff with a device attestation. Without it, nothing leaves the machine.
4. **Verifiable provenance.** The artifact is accompanied by a signed in-toto provenance statement naming the source revision, the build sandbox, the capability scope and the approver, and an independent verifier validates it with no Penumbra code. A SLSA level is stated only after checking the requirements.
5. **Bounded runaway.** An agent in a loop for hours spends no more than its ceiling (calls, money, time), measured.

### 6. Gap map to the roadmap

Needed for the acceptance scenarios and not yet planned or complete: network access for microVM guests through the L7 gateway; credential holding and injection in the gateway (new); `git-export` and `git-import`; the TPM signer and remote approval signing; provenance (ADR-0059) with in-toto export (new); guest images with real toolchains; `penumbrad` integration of the microVM tier with the tier registry; the provisioner and broker (ADR-0070). When this ADR is accepted, `TODO.md` gets a section that groups these under the first target.

### 7. Claims policy

Documentation states claims as bounded and testable, names the deployment tier, and links the acceptance scenario that checks it. Absolute wording ("impossible", "no damage at all") is not used.

### Rejected alternatives

- **Positioning as a general desktop OS that replaces existing ones.** The ecosystem argument against it is strong, and it is not what the design is good at.
- **Positioning as the safe runtime for other systems' apps.** It cannot be true: the app runs elsewhere.
- **Everything at once, with no first target.** The pieces depend on each other, and without an order none reaches a demonstrable state.
- **Claiming a SLSA level, or uniqueness of isolation, in advance.** Neither can be defended now.

## Consequences

**Positive**

- Gives the project a purpose that survives the objection: governing and proving what agents do to other systems, not running their software.
- Turns the purpose into tests, and ties open work to them, so the priority of existing proposals becomes explicit.

**Negative / open questions**

- The deployment tiers limit what can be promised on a hosted install, which is where most users start.
- Existing tools cover parts of this ground. Adoption depends on the integration (capabilities, structured approval, provenance) being clearly better to use, not only to describe.
- It adds work that is not in the roadmap yet (credential injection, provenance export), and may delay the compositor and physical I/O work.
- Approval fatigue is a risk: a gate that people click through without reading gives no protection. Acceptance scenario 3 should be judged with real reviewers.
- Whether the first target is right is a judgment for the owner. The ADR records the reasoning so it can be revisited.
