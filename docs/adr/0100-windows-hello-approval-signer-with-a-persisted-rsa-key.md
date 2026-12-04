# ADR-0100: A Windows Hello approval signer with a persisted RSA key, through a PowerShell helper

- **Status:** Accepted
- **Date:** 2026-12-05
- **Related:** [ADR-0040](0040-penumbrad-syscall-lockdown.md), [ADR-0041](0041-hardware-attested-approval-of-irreversible-commits.md), [ADR-0047](0047-os-system-abi-boundary.md), [ADR-0096](0096-secure-enclave-approval-signer-with-ephemeral-keys.md), [ADR-0097](0097-detect-macos-and-windows-hypervisors-through-system-tools.md)

## Context

ADR-0041 requires a device signature to commit irreversible effects, chose ECDSA P-256, and left the hardware signers to follow-up changes, including Windows Hello. The Windows Hello API (`KeyCredentialManager`) creates RSA 2048 keys, so it cannot be used under that scheme.

Constraints:

- `unsafe_code = "forbid"` in every crate.
- `penumbrad` runs on Linux, including inside WSL2. The whole workspace does not currently build natively on Windows.
- The syscall lockdown forbids `exec` after start-up (ADR-0040).

## Decision

This amends the signature scheme of ADR-0041.

**Verification.**

- `DevicePublicKey` holds either an ECDSA P-256 key or an RSA key (`from_rsa_spki_der`, modulus 2048 to 4096 bits). RSA approvals are RSASSA-PKCS1-v1_5 with SHA-256, which is what Windows Hello produces.
- **The enrolled key decides the algorithm.** An attestation carries only bytes, so a signer cannot choose how it is verified.
- `ApprovalAttestation::signature` becomes a byte vector. The signed bytes and the P-256 device IDs do not change.
- New `DeviceKind::WindowsHello`.
- **Dependency:** `rsa` 0.10 (RustCrypto, pure Rust) in `penumbra_capability`, used only to verify. RUSTSEC-2023-0071 concerns timing leaks in private key operations, which we do not perform.

**Signer.**

- `penumbra_hal::windows_hello::WindowsHelloSigner` runs Windows PowerShell, found by absolute path (`%SystemRoot%`, or `/mnt/c/Windows` under WSL), which calls `KeyCredentialManager`. The script is compiled into the binary. A short bootstrap goes on the command line and the script itself on standard input, because a long command line fails through WSL interop.
- **One long-lived helper, started before the lockdown.** Requests and replies are single lines over its pipes, so `penumbrad` stays locked down. Key names are restricted to `[A-Za-z0-9_-]`, and the script reads names and data only from standard input. A helper that times out or breaks the protocol is not used again.
- **The key is persisted** under the fixed name `PenumbraApproval`. It is created on first use and then reopened, so start-up needs no confirmation and the device ID is stable. An existing key is never replaced. A signature made with a different key than the one enrolled at start-up is refused.
- **`penumbrad --windows-hello-attestation`** selects it. The three attestation flags are mutually exclusive.

Rejected alternatives:

- **A TPM P-256 key through CNG (Platform Crypto Provider).** It fits ADR-0041 unchanged, but it is not Windows Hello: the confirmation is not the Hello prompt and biometrics are not assured.
- **Calling WinRT through the `windows` crate.** It would need a native Windows build of `penumbrad`, and would not work from WSL.
- **Starting PowerShell for each signature.** It needs `exec` after start-up, that is, running without the lockdown.
- **A new key on every start (as in ADR-0096).** Windows Hello asks for confirmation to create a key, and keys survive the process, so a crash would leave them behind.
- **`ring` for RSA verification.** It brings C and assembly into the pure capability layer, which Miri covers.
- **Verifying in the helper.** ADR-0041 keeps verification out of the hardware layer.

## Consequences

- Irreversible commits can require the Windows Hello PIN or biometrics for each one, from `penumbrad` on Windows or WSL.
- **Whether the key is in the TPM is not checked.** Windows may keep it in software. Key attestation is still open.
- The Windows Hello prompt does not show what is being approved. The person relies on the approval UI of `penumbrad` for that.
- The key belongs to the Windows user, not to `penumbrad`. Other programs of that user may be able to ask for signatures with it (not verified); each still needs the user's confirmation.
- The helper is not confined by the lockdown. A compromised `penumbrad` can send it only the requests the script understands.
- The helper trusts the PowerShell found at that path, as in ADR-0097.
- Deleting the key is a manual step: `cargo run -p penumbra_hal --no-default-features --example windows_hello_check -- --delete-approval-key`.
- Signing blocks the calling thread until the user answers, for at most two minutes.
- The prompt needs a logged-in desktop session. Signing over SSH is not expected to work (not tried).
- CI has no Windows job. It tests the driver against a stand-in script and verifies fixed RSA signatures; the real prompt is checked by hand with `windows_hello_check`. This has been done with a PIN, natively and from WSL. Fingerprint and face have not been tried.
- A TPM signer for Linux, tested with swtpm in CI, remains to be done.
