# ADR-0071: Physical I/O as typed hardware endpoints, with the approval gate as the safety interlock

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md invariants 1-4, ADR-0002 (side-effect levels and approval gate), ADR-0013 (`unsafe` forbidden), ADR-0041 (attested approval), ADR-0044 (replication), ADR-0047 / ADR-0055 / ADR-0056 (system ABI, devices as capabilities), ADR-0054 (shared-memory ring), ADR-0061 (delegated approval, proposed), ADR-0069 (SIMD and determinism, proposed), ADR-0070 (bootstrap, proposed), `architecture_docs_part4.md` Milestones 3 and 5

## Context

The proposal: bring serial consoles (UART) and analog or digital physical I/O (GPIO, PWM, ADC, DAC) into the system without breaking the existing design. Hardware registers and interrupts stay inside a first-layer driver. Everything above sees typed endpoints and declarative state: sensor readings as `Actual`, requested outputs as `Desired`. Outputs are physical side effects, so the shadow-branch and approval machinery (Jev, then a human in Secure Chrome) acts as the safety interlock. A serial console multiplexer separates boot trace, a recovery console, and an MCP-over-serial bridge to microcontrollers. Fast control loops stay out of the store, and a hardware watchdog returns outputs to a safe state.

The direction fits this repository. ADR-0056 already made the display and physical input into capabilities with typed operations, a root-of-trust-only grant, exclusive acquisition, a conformance suite and scripted test doubles. Physical I/O should follow that pattern. Checking the details against the code changes several parts:

- **Raw MMIO does not fit the ABI.** The proposed `unsafe fn map_mmio_region(...) -> *mut u32` cannot be written here: `penumbra_sys_abi` is safe, `no_std` and dependency-free (ADR-0055), and the workspace forbids `unsafe` even in platform crates. On a Linux host, hardware is reached through kernel interfaces (GPIO character devices, IIO, PWM, tty), through audited crates, and not through MMIO. Raw register access belongs to Milestone 5 driver tasks, under an ADR on `unsafe`, as ADR-0054 did for shared pages.
- **Approval of physical outputs meets invariant 4.** `Reversible` actions stay in a `ShadowBranch`; `Irreversible` ones freeze the branch and need a human in Secure Chrome with a device attestation (ADR-0041). The proposal has Jev auto-approve "high-risk-looking" outputs when the temperature is normal. Auto-approving an `Irreversible` effect is exactly what ADR-0061 refuses by default; it needs an owner decision and an amendment to AGENTS.md section 0. Also, not every physical output is irreversible, so the classification matters.
- **Floats in replicated state diverge.** `HardwareIoState` holds `f32`. State is hashed into Merkle leaves and compared across nodes (ADR-0062), and float behaviour differs across architectures (the point of ADR-0069). Physical quantities in state should be fixed-point integers.
- **Raw sampling should not be actions, but the dispatch rate is not the reason.** A quick measurement (release build, Windows, a small domain, no replication consumer) gave about 22,000 sequential dispatches per second (median 44 µs, 99th percentile 77 µs) and about 39,000 per second from eight concurrent producers. That is far above what serial lines deliver: 115,200 baud is roughly 300 short messages per second, and 1 Mbaud roughly 2,500. The limit is what each action costs afterwards: every action enters the replication log and the history (ADR-0044), and the log would grow with the sample rate (eight channels at 1 kHz is 8,000 entries per second). State should hold events and decimated summaries; raw waveforms stay in a ring. The measurement did not include replication or large states, and has to be repeated on the target hardware.
- **Tokens cannot express the proposed limits.** `Caveat` has six variants: side-effect ceiling, allowed actions, resource prefix, expiry, effect budget and bound subject. Pins fit a resource prefix (`/hw/gpio/14`). Numeric bounds (volts, duty cycle, slew rate) have no caveat, and `ActionMeta` has no physical magnitude (only `monetary_amount`). Adding one is a token-format change, tied to the open decision of ADR-0070.
- **Limits enforced only in the store are not a safety layer.** Token checks run in the store. A bug or compromise there must not be able to damage hardware, so the driver needs its own limits that the store cannot change.
- **Hard real time is not available in Wasm on a Linux host.** The fuel limit bounds work but not latency; a Linux kernel without `PREEMPT_RT` gives soft real time at best. Safety interlocks with microsecond deadlines belong in the driver on a real-time core, or on a separate microcontroller.
- **Some serial-console ideas conflict with other ADRs.**
  - A recovery channel that "accepts system commands" with a jumper is a standing administrative backdoor, which ADR-0070 rules out and which would be ambient authority (invariant 1).
  - Automatically registering the tools a microcontroller announces lets an untrusted device inject tool names and descriptions into an agent's tool list. Tool text from a device is untrusted data, as in ADR-0061.
  - A plain GPIO button cannot be an approval: ADR-0041 requires a signature from a registered device, and input devices that may produce `Origin::Human` are the ones granted as such (ADR-0056).
- **Devices belong to one node.** With edge-primary replication (ADR-0044) only the node that holds the hardware may run its effects.

## Decision (proposed)

### 1. Typed hardware endpoints in the system ABI

- Follow ADR-0056: a device capability is created only by the root of trust (the provisioner of ADR-0070 on a microkernel, `penumbrad` on the host), carries `read` and `write` rights, and is acquired exclusively.
- `penumbra_sys_abi` gains a small `PhysicalIoHal` of **typed operations on endpoint handles**, with no pointers and no MMIO:
  - `io_describe(endpoint)`: kind (digital in or out, analog in or out, PWM out, serial), unit, range and declared safe state;
  - `read_samples(endpoint, out)` and `wait_samples(endpoint, timeout)`, returning fixed-point integers;
  - `write_output(endpoint, value)`, `set_safe_state(endpoint)`, and `kick_watchdog(wdt)`;
  - for serial endpoints, a byte stream read and write.
- Units are integers: millivolts, microamperes, parts-per-million duty, millidegrees. No floats cross the ABI.
- IRQs are not exposed; waiting is a blocking call with a timeout. A conformance suite and simulated endpoints (`SimulatedIo`, like `ScriptedInput`) let CI check any backend without hardware.

### 2. Layers

- **Kernel or host adapter:** the only code that touches registers or kernel device files. On Linux: GPIO character devices, IIO, PWM and tty through safe crates in platform crates, each a new dependency with its own ADR.
- **Driver tasks** (native, or Wasm where latency allows): protocol parsing (UART frames, COBS), calibration, filtering. They receive typed endpoints, never MMIO.
- **`HardwareIoDomain`** (a `StateDomain`): `Actual` (decimated summaries) and `Desired` (requested outputs), in fixed point, with guards written once through `define_dual_actions!` so that the UI meter and the MCP tool agree (invariant 3).
- **Effects:** a commit of `Desired` to `Main` produces an effect that the driver applies. On boot, and after any driver restart, every output starts in its **safe state**, not at the last desired value.

### 3. Classifying physical outputs

- A device **profile** (installed with the workspace manifest and approved by a human) declares for each endpoint a **hazard class** and a safe envelope.
  - Outputs that cannot hurt or damage anything inside the envelope (a status LED, low-power PWM) are `Reversible`: they are staged in a `ShadowBranch` and committed under `RiskPolicy`.
  - Hazardous outputs (a heater, a motor above a threshold, a mains or high-voltage relay, a firmware write) are `Irreversible`: the branch freezes and a human approves in Secure Chrome with an attestation.
  - A value outside the envelope is a guard failure, not an approval request.
- Jev may approve only `Reversible` branches, as in ADR-0061. Auto-approving a hazardous output needs the standing-mandate amendment that ADR-0061 describes, decided by the owner, and is not assumed here.
- Pins are expressed as resource paths (`/hw/<device>/<kind>/<n>`) with the existing resource-prefix caveat. Numeric bounds live in the profile and are enforced by the domain guard and the driver until the token format of ADR-0070 can carry them.

### 4. Defense in depth

- **Hardware limits** (range, slew rate, maximum on-time, interlock inputs) come from the profile at provisioning. The driver enforces them on every write, whatever the store says, and they cannot be changed after boot.
- A **hardware watchdog** returns every output to its declared safe state (0 V, high impedance, or a relay open, per endpoint) when the driver stops kicking it, whether the cause is a store crash, a driver hang or a lost link.
- **Hard-deadline control loops** (PID, current limiting, over-temperature cut-off) run in the driver on a real-time core or on a separate microcontroller reached over serial. The store and the AI set targets (`SetTargetTemperature`), not duty cycles. On a general-purpose Linux host the system claims only soft real time.
- Software interlocks never replace independent hardware protection (fuses, thermal cut-offs, current limiters). The system is not certified for functional safety, and the documentation says so.

### 5. Sampling

- Raw samples go from the driver to consumers through the shared ring of ADR-0054. Waveform views read the ring directly.
- The store receives input as **events**, not as a stream. The driver parses frames and decides when something is worth an action. Triggers, which can be combined per endpoint in its profile:
  - **on change**: the value moved more than a dead band since the last report;
  - **on threshold**: the value crossed a configured limit (in either direction);
  - **periodic**: a summary (last, minimum, maximum, mean, in fixed point) at a bounded rate, with a default of 10 Hz per endpoint;
  - **on request**: a `ReadOnly` read returns the latest summary, and a fresh sample is requested through an effect whose completion comes back as a `System` action.
- Events enter as `System` actions, the same path that effect completions use. A serial line needs no real-time guarantee for this: a frame that arrives late is a late event.
- The driver never blocks its reader on the store. The store's queue is bounded, and if it is full the driver coalesces (keeps the latest value) and counts the dropped samples, so the hardware FIFO does not overflow.

### 6. Serial

- A serial port is an endpoint with a byte stream; framing (COBS or SLIP) is a driver concern.
- **Channel 0**, boot and panic trace: write-only, never readable by agents.
- **MCP over serial** to an external microcontroller: the peer is untrusted. Its identity is pinned in the device profile, and the tools it announces are registered only where they match the profile. Descriptions it sends are shown as untrusted text and never as instructions. Authority comes from the profile and the token, not from the device's announcement.
- **No recovery shell.** An emergency path is a physical-presence-gated request to the provisioner of ADR-0070 to re-provision, with an attestation. It does not accept commands.
- A GPIO line is never an approval factor and never a source of `Origin::Human`.

### 7. Streams and the core

- **The core gets no stream abstraction.** `State`, `Action` and `Effect` are serializable values that are hashed, compared and replicated (invariant 2). A stream has a handle, a position, blocking and time, so it is not a value. The core crate is also the pure layer, with no runtime and no OS. Stream-like traits already exist at the boundaries, each in the shape its layer needs (`StreamNetwork`, `InputSource`, `VmStream`, `GuestTransport`, the ADR-0054 ring), and ADR-0056 chose typed operations over a generic message protocol. A shared `Stream` trait is considered only if duplication starts to hurt.
- **What the core already has is the trigger-only interface**:
  - **in**: an `Action` with `Origin::System`, carrying a value the driver has already parsed (an event or a summary, never raw bytes);
  - **out**: an `Effect`, executed by `EffectExecutor::execute_effect(ctx, effect, cancel)`. The context holds the endpoint's capability, as the storage capability does (ADR-0049). `CancellationToken` is already passed;
  - **request and response**: an `Effect` asks for a fresh sample, and its `EffectResult` comes back as a `System` action. A long transfer (a firmware update) is one `Effect` that reports coarse progress as events.
- **The stream itself lives in the driver layer.** A serial or vsock endpoint offers a byte stream: read with a timeout, and write. In `penumbra_sys_abi` this is a small dedicated operation set on the endpoint handle, not `std::io`, because the ABI is `no_std` and dependency-free.
- **A small pump joins the two.** It is a generic component in the layer that depends on the store, and the only one that knows both sides: it takes frames from the driver, applies the trigger policy of section 5, and dispatches `System` actions through a bounded queue, coalescing and counting drops. In the other direction it turns `Effect`s into byte writes.
- **State may hold a bounded summary of a stream** (for example the last N console lines), never the stream.
- **Output from an agent** is an action with a size limit (for example `SendSerial { endpoint, bytes }`), executed as an `Effect`. An agent never holds a raw stream, and the hazard class of section 3 applies to the endpoint.

### 8. Multiple nodes

Only the node that holds a device runs its effects. Other nodes can replicate `Actual` and request `Desired` changes, which are committed and applied on the owner.

### 9. Staging

1. Simulated endpoints, the domain, the dual projection, the approval flow and the conformance suite (pure, testable in CI).
2. Serial endpoints and the MCP bridge with profile pinning.
3. Linux adapters (GPIO, IIO, PWM, tty), one dependency ADR each.
4. Watchdog and microcontroller interlock integration, tested with hardware in the loop.
5. Milestone 5 driver tasks with MMIO, under an ADR on `unsafe`.

### Rejected alternatives

- **`unsafe` MMIO and IRQ primitives in the ABI.** They cannot be built here, and they tie every backend to registers.
- **`f32` quantities in state.** Not bit-identical across nodes and not hashable.
- **Jev auto-approving `Irreversible` outputs now.** It breaks invariant 4 without the owner's decision.
- **An emergency command console.** A standing backdoor.
- **Auto-registering tools announced by a device.** It lets untrusted text shape an agent's tools.
- **Control loops inside `OsCoreStore` or an LLM-driven loop.** Latency and failure modes are wrong for physical control.
- **A stream type in the core crate.** It would put effects and time into the pure layer and force one sync or async shape on every boundary.

## Consequences

**Positive**

- Physical I/O gets the same safety model as software actions, with a physical envelope enforced independently of the store, and a defined safe state on every failure.
- The ABI stays safe and portable: the same typed calls run over Linux adapters, simulations and a future microkernel.
- CI can test the whole path without hardware.

**Negative / open questions**

- The endpoint taxonomy, the unit set and the device profile format need design, and profiles are a new thing humans must read and approve.
- Numeric bounds in tokens wait on the token format decision of ADR-0070.
- Each Linux adapter is a new dependency with its own audit.
- Real hardware behaviour (noise, calibration, latency, safe state of a given board) cannot be validated in CI; hardware-in-the-loop testing is required and is not described here.
- Whether to allow Jev to approve some hazardous outputs is an owner decision (ADR-0061).
- The rate and decimation defaults are guesses until measured.
