# ADR-0093: Boot the emulator tier in CI

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** ADR-0046, ADR-0091, ADR-0092

## Context

The TinyEMU tests (ADR-0091, ADR-0092) run only when `PENUMBRA_TINYEMU_DIR` points at artifacts that Cargo cannot build. Without it they pass as skipped, so ordinary CI could not notice a change that stopped Linux booting or broke the path from the guest to the store. The emulator, the host ABI, the guest ABI, the guest agent and the VFS can each break it.

## Decision

- **A separate workflow, `Emulator`, with one job, `Emulator Boot (TinyEMU)`,** runs on pushes to `main` and on pull requests. It installs Nix and the `riscv64gc-unknown-linux-musl` target and runs `task emulator-test`, the same command developers run.
- **The job checks the log for markers from the guest**, because the tests pass when they are skipped.
- **The job always reports a result** and skips its steps for documentation-only changes, so it can be made a required status check. Making it required is a branch protection setting and is not part of this change.
- **The demo guest is downloaded by hash during the build and is neither stored in the repository nor uploaded as an artifact**, as ADR-0091 requires.

Rejected alternatives:

- **Adding the steps to `Test & Build`.** It would make every Rust check wait for Nix and a second, release-mode build.
- **Running only when emulator paths change.** The tests cross the sandbox, guest ABI, store and VFS crates; a path list would miss regressions.
- **A scheduled run.** A break would be found after it had been merged.

## Consequences

- A change that stops the emulator tier from booting or the guest from editing the VFS is visible on the pull request.
- Each non-documentation pull request spends additional runner time.
- The build depends on `bellard.org` serving the TinyEMU source and the demo guest, unless the runner gets them from a Nix cache. An outage there fails the job.
- Until the check is made required, a failing run does not block a merge.
