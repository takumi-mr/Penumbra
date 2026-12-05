# ADR-0101: A TPM 2.0 approval signer that speaks TPM commands directly, with a PIN typed on the terminal

- **Status:** Accepted
- **Date:** 2026-12-05
- **Related:** [ADR-0013](0013-forbid-unsafe-and-verify-with-miri.md), [ADR-0040](0040-penumbrad-syscall-lockdown.md), [ADR-0041](0041-hardware-attested-approval-of-irreversible-commits.md), [ADR-0046](0046-pid1-image-with-nix.md), [ADR-0047](0047-os-system-abi-boundary.md), [ADR-0100](0100-windows-hello-approval-signer-with-a-persisted-rsa-key.md)

## Context

ADR-0041 requires a device signature to commit irreversible effects, with biometric or PIN user verification, and names TPM 2.0 as one device, tested with swtpm in CI. A TPM holds ECDSA P-256 keys, so the signature scheme needs no change. A TPM has no screen: the PIN has to be collected by software and carried to the chip.

Constraints:

- `unsafe_code = "forbid"` in every crate.
- The PID 1 image is a static binary without C libraries (ADR-0046).
- The syscall lockdown forbids opening files and `exec` after start-up (ADR-0040).

## Decision

- **`penumbra_hal::tpm::TpmSigner`** (Linux), registered as `DeviceKind::Tpm`. It builds the few TPM 2.0 commands it needs itself, over `/dev/tpmrm0`.
- **The key** is a non-restricted P-256 signing key created inside the TPM as a child of the standard ECC storage key (owner hierarchy, empty owner authorization). The PIN (6 to 32 bytes) is its authorization value, and dictionary attack protection applies (`noDA` is not set).
- **Persistence:** the TPM-wrapped key blob is saved in a `0600` file (default `~/.config/penumbra/tpm-approval.key`). Nothing is made persistent in the TPM, and no TPM setting is changed. The storage key is recreated for each use and flushed. Its name is recorded in the file and checked, so a file from another or a cleared TPM is refused.
- **The PIN on the wire:** HMAC authorization sessions salted by ECDH to the storage key. Signing never sends the PIN; creating the key sends it under the session's XOR parameter encryption. Response HMACs are verified.
- **PIN entry:** read from `/dev/tty` with echo off, after showing the effect summary. An empty line cancels. A wrong PIN is not retried.
- **`penumbrad --tpm-attestation`** (`--tpm-device`, `--tpm-key`) opens the device, the terminal and the key file before the lockdown, creating the key on first use. The attestation flags are mutually exclusive.
- **Dependencies:** `p256` gains its `ecdh` feature in `penumbra_hal`; `hmac`, `sha2` and `zeroize` are used directly.
- **CI** installs swtpm and runs `tests/tpm_swtpm.rs` against it. Without `PENUMBRA_SWTPM` the tests pass without doing anything.

Rejected alternatives:

- **A key derived by `TPM2_CreatePrimary` from a fixed template**, which would need no file. The authorization value is not part of the derivation, so anyone who can use the owner hierarchy could recreate the same key with a PIN of their own.
- **`tss-esapi` over the C library `tpm2-tss`.** Proven, but a C dependency that the static PID 1 build would have to carry.
- **Running `tpm2-tools`.** Needs `exec` after the lockdown and passing the PIN to another process.
- **Password authorization.** It sends the PIN in clear over the bus to a discrete TPM.
- **Unsalted HMAC sessions.** A recorded exchange would allow guessing the PIN offline, past the dictionary attack protection.
- **AES-CFB parameter encryption.** XOR obfuscation needs only the HMAC we already have.

## Consequences

- On Linux with a TPM 2.0, irreversible commits can require a key that cannot leave the chip, and its PIN for each one. Checked with swtpm and on one physical x86_64 machine.
- We own protocol and session code that a library would otherwise provide.
- **The storage key is trusted when the key is created.** Without checking the endorsement key certificate, something that can rewrite the bus at that moment could learn the new PIN. Key attestation is still open.
- Whoever can read the key file and use the TPM can try PINs, at the rate the TPM allows. The lockout they cause applies to the whole TPM, including other uses of it.
- A PIN typed on a terminal is only as safe as that terminal and the user's session.
- A TPM whose owner hierarchy has an authorization value is not supported.
- `penumbrad` needs a controlling terminal, and access to `/dev/tpmrm0` (usually the `tss` group). `--kms` is refused, as its key presses also reach the console. The PID 1 image has no TPM driver yet.
- Signing blocks the calling thread until the PIN is entered, with no time limit.
- Losing the key file loses the key.
