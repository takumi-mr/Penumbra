# ADR-0103: Give the emulated guest the host's clock, but no entropy yet

- **Status:** Accepted
- **Date:** 2026-12-05
- **Related:** ADR-0048, ADR-0090, ADR-0091, ADR-0092, ADR-0102

## Context

The emulator ABI had no clock and no entropy (ADR-0090), and virtual time is the instruction count (ADR-0091). The emulated Linux therefore started in 1970. The plan was to import both from the injected environment (ADR-0048) and to hand them to the guest.

Measuring the entropy half on the demo guest (Linux 4.15) showed that it does nothing. The guest agent wrote 32 bytes from the host into `/dev/urandom`, which mixes them in without crediting them; crediting needs an `ioctl` with no safe wrapper, and `unsafe` is forbidden. With two different seeds, `/dev/urandom` returned identical bytes, also after 700 s of virtual time. The kernel counted 5 bits of entropy. The likely reason is that it does not move its input pool into the generator without enough credit. The demo kernel has no `virtio-rng` or other hardware RNG driver.

## Decision

- **The emulator ABI gains one import, `clock_now_ms`.** It is added to version 2: modules that do not import it are unaffected.
- **The backend is built with an injected `Clock`**, not a whole `Environment`, so the tier holds no entropy source.
- **TinyEMU serves the clock on a third virtio console, `/dev/hvc2`.** Writing a byte returns the time in milliseconds as a little-endian `u64`. The host is asked only when the guest asks.
- **The guest agent sets the guest's clock with `--clock <device>`.**
- **No entropy is passed to the guest.** A mechanism that has no effect would suggest that the guest's random numbers are sound.

Rejected alternatives:

- **Passing a seed anyway, for newer kernels.** No guest in this repository could show that it works.
- **A `virtio-rng` device and a self-built RISC-V kernel.** This is what a fix needs, but the repository does not build guest kernels for this tier, and the device would be new code in a front end that may be replaced.
- **The clock over the guest ABI.** It is a protocol checked against the capability token and shared with the microVM tier, whose guests have their own clock.
- **Making TinyEMU's real-time clock device follow the host.** Virtual time would stop being the instruction count, and the host would be consulted without the guest asking.

## Consequences

- A guest can have a correct date, for example for certificate checks or file times. It is set once; afterwards it advances with virtual time and drifts from the host, and idle periods are skipped.
- A run whose guest does not ask for the time is as deterministic as before. With a manual clock, so is one that does.
- **Random numbers generated in the emulated guest are predictable**: the machine boots the same way every time. Keys, tokens and nonces must not be generated there. This was already so before this decision.
- Fixing it needs a hardware RNG device in the emulator and a guest kernel with its driver. A rewrite of the emulator in Rust, which is being considered in place of TinyEMU, is a natural place for the device.
- Any process in the guest that can open the device can read the host's wall clock.
