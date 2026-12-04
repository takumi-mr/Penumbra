# ADR-0096: A Secure Enclave approval signer with ephemeral keys, through `security-framework`

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** [ADR-0041](0041-hardware-attested-approval-of-irreversible-commits.md), [ADR-0047](0047-os-system-abi-boundary.md)

## Context

ADR-0041 requires a device signature to commit irreversible effects, and left the hardware signers to follow-up changes. The only signer so far is the in-memory development key. On macOS, the Secure Enclave holds P-256 keys, which is the curve ADR-0041 chose, and can require user verification for every signature.

Constraints:

- `unsafe_code = "forbid"` in every crate.
- Keeping a Secure Enclave key in the data-protection keychain needs an entitlement from a provisioning profile, which an unsigned `cargo` build does not have.

## Decision

- **`penumbra_hal::secure_enclave::SecureEnclaveSigner`** (macOS only), behind the existing `ApprovalSigner` trait, registered as `DeviceKind::SecureEnclave`.
- **The key is not persisted.** It is created in the Secure Enclave at start-up and never stored in a keychain, so it needs no entitlement and no code signing. It is lost when the process exits, and is enrolled again at the next start, like the development key.
- **User verification for every signature:** access control `PrivateKeyUsage | UserPresence`, with protection `AccessibleWhenUnlockedThisDeviceOnly`. `UserPresence` means Touch ID, with the login password as the fallback.
- **Signature format:** the Security framework returns DER (X9.62). The pure `ApprovalAttestation::from_der_signature` converts it to the fixed 64-byte form, so the conversion is tested on every platform.
- **Dependencies:** `security-framework` 3.7 (safe wrappers over the Security framework) and `security-framework-sys` 2.17 (used only for the access control flag constants), on macOS only. Both are added to the OS binding crates that only platform crates may depend on (`check-core-purity.sh`, ADR-0047).
- **`penumbrad --secure-enclave-attestation`** creates the signer. It cannot be combined with `--dev-attestation`.

Rejected alternatives:

- **Persisting the key in the keychain.** It needs an App ID and a provisioning profile (a paid developer account) and a signed bundle. This can come with a distributable macOS build.
- **CryptoKit with its wrapped `dataRepresentation` saved to a file.** It needs a Swift bridge, that is, FFI with `unsafe` or a helper process.
- **Raw bindings (`objc2-security`).** They need `unsafe` in our code.
- **`BiometryAny` instead of `UserPresence`.** It leaves no way to approve when the sensor fails; ADR-0041 allows "biometric or PIN".

## Consequences

- On a Mac, irreversible commits can require a key that cannot leave the hardware, and a person's confirmation for each one.
- Because the key is new on every start, it identifies this run, not an enrolled device: whoever starts `penumbrad` enrols the key. Durable enrolment needs persistence.
- Signing blocks the calling thread until the user answers. In window mode the UI does not redraw during the prompt. Moving signing off the UI thread is follow-up work.
- The prompt needs a graphical login session; signing over SSH is not supported.
- CI has no macOS job, so the macOS code is checked only on a real Mac, by hand: `cargo run -p penumbra_hal --no-default-features --example secure_enclave_check`. A macOS lint job is follow-up work.
- `security-framework` is marked as looking for a maintainer upstream.
