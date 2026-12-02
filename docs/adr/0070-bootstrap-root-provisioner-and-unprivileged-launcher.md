# ADR-0070: Bootstrap with a Root Provisioner that delegates bounded authority, and an unprivileged launcher

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md invariants 1, 2 and 4, ADR-0001 (capability tokens), ADR-0002 (side-effect levels and approval gate), ADR-0017 / ADR-0019 / ADR-0026 (compositor, Scene IR spoof rejection, Secure Chrome), ADR-0040 (syscall lockdown), ADR-0041 (attested approval), ADR-0046 (PID 1 image), ADR-0060 / ADR-0067 (microVM tier), ADR-0061 and ADR-0063 (proposed), `architecture_docs_part4.md` Milestones 3 and 5

## Context

The proposal: the launcher (the workspace chooser and command bar on the spatial compositor) must hold no privilege. If it did, every app or agent it starts could inherit or leak that privilege (a confused deputy, as in POSIX). So:

1. A tiny **Root Provisioner** runs first. It receives the master capability set, splits and attenuates it for each component (store, compositor, supervisor, launcher), then discards its own master authority.
2. The **launcher** is an ordinary UI component. It gets only: read access to workspace metadata, the right to send a spawn request, and human input for the command bar. It cannot fork or exec.
3. Spawning is done by a **Capability Broker** that reads the workspace's manifest and cuts a new token for it. The launcher never touches the new instance.
4. A compromised launcher is contained by Secure Chrome approval for risky spawns, and by being stateless and restartable.

Checking this against the repository:

- **Today everything is one process.** `penumbrad` creates one `CapabilityAuthority` with a fresh random `root_secret`, passes an `Arc` of it to the store, mints demo tokens with `approve_manifest`, and runs the store, shell and compositor in the same address space. No separation exists to be weakened, but none can be claimed either.
- **The authority both mints and verifies, with one secret.** Tokens are HMAC chains (ADR-0001). To verify a token the store needs the same `root_secret` that mints it. So after bootstrap the store, the component that checks every action, can mint any token. "The provisioner hands out attenuated authority and then discards the master" is not achievable with this token format: someone must keep the secret to verify.
- **The proposal's own flow keeps a master.** The Capability Broker cuts new tokens from the master at every spawn. Whatever it holds is, in effect, a root. "Nothing in the system holds root" can be true only if the Broker's minting power is itself bounded.
- **Spawning needs OS privilege, separate from minting.** Starting a sandbox needs `exec` and, for a microVM, `/dev/kvm`. The lockdown denies `exec` (ADR-0040), and ADR-0067 left "a launch before the lockdown or a privileged launcher" open. This is the privileged launcher, and it is a different power from minting tokens.
- **Approval already exists as a mechanism.** A manifest has a risk score (`CapabilityManifest::risk_score`), the store's `RiskPolicy` decides whether a branch needs approval, and Secure Chrome (Layer 2, owned by the compositor) collects it with a device attestation (ADR-0041). A spawn should use that path instead of a parallel one.
- **A new `Envelope` variant would bypass it.** `Envelope` is the store's protocol (dispatch, approve, reject, replication). A `SpawnWorkspace` envelope would skip guards, risk scoring, the diff the human sees, and the effect machinery of invariant 2.
- **The launcher is not yet separable.** UI components today are native Rust producing `ViewNodeIr` inside the shell process. Being unprivileged and restartable requires its output to cross the Scene IR builder (ADR-0019), which rejects spoofed layers, and to run in its own sandbox. That is a precondition, not a given.
- **"Restart in microseconds" is optimistic.** Instantiating a precompiled Wasm module takes microseconds to milliseconds; a native process or a microVM takes far longer.

## Decision (proposed)

### 1. The property to aim for

After boot, no UI, agent, driver or store holds ambient authority. Two small components hold **bounded** power, and their powers are disjoint:

- **Broker**: may mint tokens, only within a **ceiling** fixed at boot. It has no `exec`, no KVM, no network and no UI.
- **Spawner**: may start sandboxes (`exec`, `/dev/kvm`), but cannot mint. It starts only what a valid token, delivered by the Broker, describes.

Compromising the Broker yields tokens within the ceiling but no way to run code. Compromising the Spawner yields the ability to start sandboxes but no authority to give them. Neither is "root", and neither is hidden: both are named, minimal and audited.

### 2. Stage 1: the Root Provisioner

- It is a tiny, non-UI, no-network process that runs first (PID 1 in Milestone 3, the initial task in Milestone 5), from a verified configuration.
- It holds the root signing key only during boot. It issues each component its trust anchors and its delegation: the store receives the verifying key, the Broker receives a **ceiling-bounded delegation**, the supervisor receives an approver token capped as in ADR-0061, the compositor receives display and Layer 2 control, and the launcher receives section 4's three rights. It then zeroizes the key and exits.
- The ceiling is a caveat set that the verifier enforces on everything the Broker mints: resource prefixes, destinations, a maximum side-effect level (`Reversible` by default), budgets, and a lifetime. Anything above it needs a human attestation (ADR-0041), not a Broker decision.
- Changing the ceiling or the installed manifests takes a reboot through the provisioner, or a human-attested update shown in Secure Chrome. There is no standing administrative backdoor.

### 3. The token format must allow verifying without minting

This is the largest open decision and needs its own ADR before any code:

- **Option A: signature-rooted tokens.** The root key signs a delegation; the Broker's tokens chain from it and are checked against a public key, with attenuation by caveat blocks. The store holds only the public key, so a compromised store cannot mint. This is what makes "the master is destroyed" true. It changes the token format, every verification site, and ADR-0001.
- **Option B: keep HMAC.** The store keeps the secret and remains an effective root. The separation of the launcher, Broker and Spawner still helps, but the claim of "no root" must not be made.

Until that decision is made, the in-process `CapabilityAuthority` stays as it is, and nothing in this ADR is claimed for it.

### 4. The launcher

- It is a `#[ui_component]` app in its own sandbox. Its output goes through the Scene IR builder, so it cannot draw in Layer 2 (ADR-0019).
- Its rights: read the workspace metadata projection (names and thumbnails only, no contents, no keys); draw in its own region; receive keyboard and touch input as routed by the compositor.
- It has **no** spawn power at all. It is a view of the store's snapshot, and it keeps no state.

### 5. Spawning is a domain action, approved the normal way

- A workspace launcher domain (a `StateDomain`) has an action `SpawnWorkspace { workspace_id, profile }`, not a new `Envelope` variant.
- **Origin.** A physical click or key on a launcher control is turned into a `Human` action by the compositor, which owns hit-testing and input routing (ADR-0026, ADR-0063). The launcher cannot claim a human origin. A typed command-bar intent is an `Agent` action under a token that holds only the request right, and always goes through approval unless `RiskPolicy` allows it.
- **Guard.** The workspace must be an installed manifest, and the requested profile must be a subset of it (attenuation only). A manifest above the Broker's ceiling fails here.
- **Approval.** The manifest's risk score and `RiskPolicy` decide. Where approval is needed, Secure Chrome shows the manifest's summary rendered by the compositor from the manifest itself, never from text the launcher supplied.
- **Effect.** After approval the effect runs: the Broker mints the token, the Spawner starts the Wasm or microVM sandbox bound to it (ADR-0064, ADR-0067), and the launcher receives only an opaque workspace handle and status.

### 6. When the launcher is compromised

It can draw misleading content inside its own region, and submit requests. Those requests pass the guard, the risk policy and, for risky ones, a human approval whose text it cannot influence. Spawn requests are rate-limited per origin. It is run under fuel and memory limits and replaced by a fresh instance on any anomaly.

### 7. Staging

1. **Now (Milestones 1-2, in-process).** Split the minting and verifying roles in code (a minter type and a verifier type) and add the launcher domain, so that the interfaces exist before the processes do. No security claim.
2. **Milestone 3.** The provisioner is PID 1. The store, compositor, supervisor, Broker and Spawner become separate processes, each applying its own lockdown (ADR-0040) after the provisioner has started them and passed their trust anchors and descriptors. The Spawner is the "privileged launcher" of ADR-0067.
3. **Milestone 5.** The same roles become kernel capability tasks over the system ABI.

### Rejected alternatives

- **A privileged launcher.** The confused deputy this proposal exists to avoid.
- **A launcher that sends a spawn envelope the store trusts.** It bypasses guards, risk scoring and the diff shown to the human.
- **One component for both minting and spawning.** Its compromise would give both the authority and the means to run code.
- **Claiming "the master is destroyed" while keeping HMAC verification in the store.** The store would hold the root.
- **Letting the launcher pass the profile and rendered summary to the approval screen.** The text a human approves must come from the manifest.

## Consequences

**Positive**

- No UI, agent or driver has ambient authority. A compromised launcher cannot escalate beyond what an approved manifest allows.
- The two bounded roles name where privilege lives, and give the microVM launch problem of ADR-0067 a home.
- Spawning reuses the guard, risk, approval and effect machinery instead of a second path.

**Negative / open questions**

- The token format decision (section 3) is large, and until it is made the "no root" claim does not hold.
- Splitting `penumbrad` into processes is a major change, with its own failure modes: boot ordering, descriptor passing, supervision and logging.
- The Broker and Spawner are still part of the trusted base, and must stay tiny and reviewed.
- Because the provisioner's keys vanish after boot, every reboot starts from a fresh root. Tokens do not survive reboots, and tokens that cross nodes (ADR-0044, ADR-0045) need their own trust arrangement.
- Recovery needs a defined path: how a human changes the ceiling or reinstalls a manifest on a machine whose provisioner has already exited.
- The launcher's sandbox and Scene IR boundary must exist first; today it would run inside the shell.
