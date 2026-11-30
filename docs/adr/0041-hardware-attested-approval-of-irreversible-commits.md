# ADR-0041: Require a device signature to commit irreversible effects, with a HAL crate for signers

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0002 (approval gate), ADR-0005 (auto-rebase), ADR-0010 (loopback console weakness), ADR-0016 (hardware-attested approvals, Proposed), ADR-0030 (crate layering), `architecture_docs_part1.md` §3 (layer 1: minimal HAL, TPM / Secure Enclave), `TODO.md` `feat/hardware-attestation`

## Context

An `Irreversible` effect (ADR-0002) is committed when anything holding a `StoreHandle` calls `approve_branch` with a user id. Nothing proves that the named human actually approved. ADR-0010 lists the consequence: any local process with the approval console token can approve. ADR-0016 requires irreversible commits to carry a hardware-attested signature from the user's device (TPM or Secure Enclave). The design doc places that device access in a minimal HAL layer.

The verification must stay out of the hardware layer. The store and the UI layers may not depend on device drivers (ADR-0030), and the check has to be testable in CI without a TPM.

## Decision

**Signature scheme and binding.**

- Approvals are ECDSA P-256 / SHA-256 signatures. This is the curve that both TPM 2.0 and the Secure Enclave support.
- The store issues an `ApprovalChallenge` per frozen branch. It binds:
  - branch id and effect id
  - base revision
  - approver user id
  - a store-generated nonce
  - the effect summary shown to the human
  - a SHA-256 digest of the serialized effect and branch diff
- The signed bytes are domain-separated (`penumbra/approval-attestation/v1`) and length-prefixed.
- The store rebuilds the challenge from the current branch at commit time. If an auto-rebase (ADR-0005) changes the base revision or the refreshed effect, an earlier signature no longer verifies, and the human must sign again.

**Enforcement in the store.**

- A branch with a `pending_effect` (the only kind that carries an `Irreversible` effect) commits only with an `ApprovalAttestation`.
- The attestation must verify against a device that is registered to the approving user in the `DeviceRegistry`.
- The registry is supplied once at start-up through `StoreConfig` and cannot be changed afterwards. An empty registry means irreversible effects cannot be committed at all, and that is the default for `spawn` / `spawn_with_policy`.
- Reversible branches, including risk-escalated ones (ADR-0009), still approve without a signature.
- New `StoreHandle` methods:
  - `approval_challenge`
  - `approve_branch_attested`
  - `approve_branch_with_signer`, which fetches the challenge, signs it and approves.
- New errors: `StoreError::AttestationRequired` and `AttestationRejected`.

**Layering.**

- The pure capability layer (`penumbra_capability::attestation`) holds:
  - the challenge and attestation types
  - `DeviceRegistry` and verification
  - the `ApprovalSigner` trait
- Store, console and shell depend only on the trait.
- Device implementations live in a new crate, `penumbra_hal` (`crates/hal/`). This is the design's layer-1 HAL. Only `penumbrad` depends on it, and `check-core-purity.sh` enforces that.
- The HAL is reserved for hardware access. The host-OS syscall lockdown stays in `penumbra_lockdown` (ADR-0040). The M5 kernel boundary (`feat/hal-crate-split`) will be added to `penumbra_hal`.

**Backends now and later.**

- This change ships only `SoftwareSigner`: an in-memory key with no user verification, registered as `DeviceKind::Software`. The store logs a warning on every approval it signs.
- `penumbrad` creates one only with `--dev-attestation` and registers it for the mode's approver. The `task demo` / `mcp` / `interactive` / `mini-app` tasks pass that flag.
- Without the flag, irreversible approvals are refused. The boot demo shows the refusal and skips the effect.
- TPM 2.0 (including Windows Hello) and Secure Enclave signers with biometric or PIN user verification come in follow-up changes, behind the same trait.

**Dependency.** `p256` 0.14 (RustCrypto, pure Rust, no `unsafe` in our code) provides ECDSA. It brings about 30 RustCrypto crates transitively. `sha2` 0.11 is pinned to 0.11.1, because 0.11.2 was yanked and 0.11.3 is under two weeks old. `getrandom` 0.2, already in the tree, seeds the software key.

**Rejected alternatives:**

- **Ed25519.** The Secure Enclave and most TPMs cannot hold Ed25519 keys.
- **WebAuthn / CTAP authenticators.** These need browser-style origin binding and a CBOR stack. They may be added later as another `ApprovalSigner`.
- **Verifying inside the HAL.** That would make the store depend on hardware code, and the check could not run in CI.
- **Runtime device enrolment through `StoreHandle`.** Any in-process caller could register its own key. Enrolment stays a start-up decision.
- **Accepting the software key by default.** It would make the requirement meaningless outside explicit development runs.
- **Key attestation (TPM EK certificates, Apple App Attest)** to prove that a key is hardware-resident. Deferred: today the operator vouches for each key at enrolment.

## Consequences

**Positive**

- A process that can reach the approval console or a `StoreHandle`, but not the approver's device, can no longer commit irreversible effects. This narrows ADR-0010's weakness.
- A signature approves exactly one effect on one base state. It cannot be replayed on another branch, and it goes stale if `Main` moves underneath it.
- Tests cover acceptance and every rejection path:
  - unsigned approval
  - unregistered device
  - another user's device
  - replay on another branch
  - stale signature after a rebase
  - a challenge the store never issued
- A mutation check confirms that the tests fail when verification is removed.

**Negative / follow-up**

- Until hardware signers land, `--dev-attestation` is a development convenience with no security value. Anyone who can run `penumbrad` with the flag can approve.
- `approve_branch` without a signer now fails for irreversible branches. Callers must pass a signer (console `with_signer`, `MiniAppRuntime::spawn_demo(signer)`, `run_mini_app_window(rt, signer)`).
- ECDSA is too slow under Miri (minutes per test). Tests that sign or verify are ignored under Miri and run in `cargo test`. Miri still covers the pure digest logic.
- The approval console signs in the server process. With a hardware signer, the user-verification prompt therefore appears on the machine that runs `penumbrad`, which is the only machine the loopback-only console can reach. Remote approvals (ADR-0016) will need the challenge to travel to the user's device.
- Hardware backends with tests (swtpm in CI for TPM) and key attestation remain open.
