//! The emulator tier as a [`SandboxBackend`] (`EmulatedWasm`, ADR-0060 / ADR-0090 / ADR-0102).
//!
//! It is the fallback for OS-class work on hosts without hardware virtualization: a CPU
//! emulator, itself a Wasm module, runs a native image. The deployment supplies the emulator;
//! this module only hosts it, under limits, with the capability token kept on the host. It is
//! slow, so [`SandboxRegistry::select`](penumbra_sandbox::SandboxRegistry::select) picks it only
//! when the caller's `EmulationPolicy` is `Allow`.
//!
//! The image is an [`ImageManifest`], as on the microVM tier. The host opens the files it names
//! in the image store the backend was built with, and the emulator reads them piece by piece.
//!
//! # Emulator ABI, version 2
//!
//! The emulator is a Wasm **core module** that exports its 32-bit `memory` and
//! `penumbra_emu_v2_run: () -> i32` (zero means a clean finish). It may import only these
//! functions from the module [`EMULATOR_IMPORT_MODULE`]; WASI and anything else is refused when
//! the backend is built. Negative results are codes from `penumbra_guest_abi::codes`.
//!
//! | Import | Meaning |
//! | :-- | :-- |
//! | `memory_mib() -> i32` | The guest machine's RAM, from the manifest. |
//! | `part_size(part: i32, index: i32) -> i64` | Length of a part of the image (see [`parts`]); -1 if the image has no such part. |
//! | `part_read(part: i32, index: i32, offset: i64, ptr: i32, len: i32) -> i32` | Copies bytes of a part into memory; returns how many (0 at the end). |
//! | `console_write(ptr: i32, len: i32) -> i32` | Appends to the console. Only the last [`CONSOLE_CAPACITY`] bytes are kept. |
//! | `guest_call(ptr: i32, len: i32) -> i32` | Sends one guest ABI request message (ADR-0066) for the emulated guest; returns the reply's length. |
//! | `guest_reply(ptr: i32, cap: i32) -> i32` | Copies the last reply; returns its length. |
//! | `clock_now_ms() -> i64` | The wall clock, in milliseconds since the Unix epoch. |
//!
//! The clock is the one the backend was built with (ADR-0048 / ADR-0103). There is deliberately
//! no entropy, file or socket import (ADR-0049 / ADR-0050 / ADR-0103): the emulator reads only
//! the files its image names, and the only way out of it is the guest ABI, checked against the
//! token.
//!
//! # Limits
//!
//! `SandboxLimits::cpu_budget` is Wasm fuel, spent by the *emulator's* instructions, so one
//! guest instruction costs many units. A wall-clock limit (epoch interruption) and a memory
//! limit come from [`EmulatorConfig`].
//!
//! The console is also available through [`SandboxSession::console`], which is how the output of
//! a session that ran out of a limit or trapped can be read.

use crate::sandbox::WasmSandboxError;
use penumbra_capability::env::Clock;
use penumbra_capability::storage::{ImageFile, ImageStorage};
use penumbra_core::core_types::StateDomain;
use penumbra_guest_abi::codes::{
    HOST_RC_INTERNAL_ERROR, HOST_RC_MEMORY_OOB, HOST_RC_OK, HOST_RC_PARSE_ERROR,
};
use penumbra_guest_abi::wire::MAX_MESSAGE_BYTES;
use penumbra_guest_abi::{GuestProxy, McpGateway};
use penumbra_sandbox::{
    BoxFuture, ConsoleHandle, ConsoleView, ImageFormat, ImageManifest, SandboxBackend,
    SandboxError, SandboxReport, SandboxSession, SandboxSpec, SandboxTier, TierAvailability,
};
use penumbra_store::StoreHandle;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use wasmtime::{
    Caller, Config, Engine, Extern, ExternType, InstancePre, Linker, Module, Store, StoreLimits,
    StoreLimitsBuilder, Trap, UpdateDeadline, ValType,
};

/// The Wasm import module of the emulator ABI. The version is part of the name.
pub const EMULATOR_IMPORT_MODULE: &str = "penumbra_emu_v2";

/// The function an emulator module exports.
pub const EMULATOR_ENTRY: &str = "penumbra_emu_v2_run";

/// The part numbers of `part_size` and `part_read`. `index` is 0 except for disks.
pub mod parts {
    /// The manifest's `arch`, as text.
    pub const ARCH: i32 = 0;
    pub const FIRMWARE: i32 = 1;
    pub const KERNEL: i32 = 2;
    pub const INITRD: i32 = 3;
    /// Index 0 is the root disk, if the image has one; the others follow in order.
    pub const DISK: i32 = 4;
    /// The kernel command line.
    pub const BOOT_ARGS: i32 = 5;
    /// Console output to wait for before typing the input.
    pub const CONSOLE_AFTER: i32 = 6;
    /// Text to type into the console.
    pub const CONSOLE_INPUT: i32 = 7;
}

/// How much console output is kept.
pub const CONSOLE_CAPACITY: usize = 64 * 1024;

const FORMATS: &[ImageFormat] = &[ImageFormat::DiskImage];
const WASM_PAGE: u64 = 64 * 1024;
const TICK: Duration = Duration::from_millis(10);
const MAX_TABLES: usize = 4;
const MAX_TABLE_ELEMENTS: usize = 100_000;

/// Host limits of every emulator session, beyond the per-session fuel budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmulatorConfig {
    /// A session that runs longer is interrupted, however much fuel it has left.
    pub max_wall_time: Duration,
    /// Upper bound of the emulator's linear memory, which holds the emulated machine's RAM.
    pub max_memory_bytes: usize,
}

impl Default for EmulatorConfig {
    fn default() -> Self {
        Self {
            max_wall_time: Duration::from_secs(600),
            max_memory_bytes: 1 << 30,
        }
    }
}

/// The last [`CONSOLE_CAPACITY`] bytes of a session's console, shared with its handles.
#[derive(Debug, Default)]
struct Console(Mutex<Vec<u8>>);

impl Console {
    fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, written: &[u8]) {
        let kept = &written[written.len().saturating_sub(CONSOLE_CAPACITY)..];
        let mut bytes = self.bytes();
        let excess = (bytes.len() + kept.len()).saturating_sub(CONSOLE_CAPACITY);
        bytes.drain(..excess);
        bytes.extend_from_slice(kept);
    }
}

impl ConsoleView for Console {
    fn snapshot(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }
}

/// One part of the image: text from the manifest, or a file it names.
#[derive(Debug)]
enum Part {
    Text(Vec<u8>),
    File(Box<dyn ImageFile>),
}

impl Part {
    fn size(&self) -> u64 {
        match self {
            Self::Text(bytes) => bytes.len() as u64,
            Self::File(file) => file.size(),
        }
    }

    /// Fills `buf` from `offset`; the caller keeps the range inside the part.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        match self {
            Self::Text(bytes) => {
                let source = usize::try_from(offset)
                    .ok()
                    .and_then(|start| bytes.get(start..start.checked_add(buf.len())?))
                    .ok_or_else(|| "read past the end of the part".to_string())?;
                buf.copy_from_slice(source);
                Ok(())
            }
            Self::File(file) => file.read_at(offset, buf),
        }
    }
}

/// The guest machine a session emulates.
#[derive(Debug)]
struct Machine {
    memory_mib: u32,
    parts: BTreeMap<(i32, i32), Part>,
}

impl Machine {
    /// Opens every file the manifest names, so that a missing one fails the start.
    fn open(manifest: ImageManifest, images: &dyn ImageStorage) -> Result<Self, SandboxError> {
        let file = |name: &str| {
            images
                .open_image(name)
                .map(Part::File)
                .map_err(SandboxError::ImageRejected)
        };
        let mut found = BTreeMap::new();
        for (index, name) in (0..).zip(manifest.disks()) {
            found.insert((parts::DISK, index), file(name)?);
        }
        for (part, name) in [
            (parts::FIRMWARE, manifest.firmware.as_deref()),
            (parts::KERNEL, Some(manifest.kernel.as_str())),
            (parts::INITRD, manifest.initrd.as_deref()),
        ] {
            if let Some(name) = name {
                found.insert((part, 0), file(name)?);
            }
        }
        let script = manifest.console_script;
        for (part, text) in [
            (parts::ARCH, manifest.arch.map(|a| a.name().to_string())),
            (parts::BOOT_ARGS, Some(manifest.boot_args)),
            (
                parts::CONSOLE_AFTER,
                script.as_ref().map(|s| s.after.clone()),
            ),
            (parts::CONSOLE_INPUT, script.map(|s| s.input)),
        ] {
            if let Some(text) = text {
                found.insert((part, 0), Part::Text(text.into_bytes()));
            }
        }
        Ok(Self {
            memory_mib: manifest.memory_mib,
            parts: found,
        })
    }
}

/// Host state of one session. The token is inside `proxy` and never reaches linear memory.
struct EmulatorState<D: StateDomain> {
    proxy: GuestProxy<D>,
    rt: tokio::runtime::Handle,
    machine: Machine,
    clock: Arc<dyn Clock>,
    console: Arc<Console>,
    reply: Vec<u8>,
    limits: StoreLimits,
}

/// The slow, portable tier for OS-class work: a deployment-supplied emulator inside Wasmtime.
pub struct EmulatedWasmBackend<D: StateDomain> {
    engine: Engine,
    emulator: InstancePre<EmulatorState<D>>,
    config: EmulatorConfig,
    store: StoreHandle<D>,
    images: Arc<dyn ImageStorage>,
    clock: Arc<dyn Clock>,
}

impl<D: StateDomain> std::fmt::Debug for EmulatedWasmBackend<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmulatedWasmBackend")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> EmulatedWasmBackend<D> {
    /// Compiles the emulator module (binary or WAT) and checks it against the emulator ABI.
    /// Nothing in it runs yet. `images` is the image store that manifests' file names refer to,
    /// and `clock` is the wall clock the emulator is given.
    ///
    /// # Errors
    /// [`WasmSandboxError::CompileFailed`] for a bad module, [`WasmSandboxError::EntryNotFound`]
    /// without the entry export, [`WasmSandboxError::InstantiateFailed`] for imports outside the
    /// ABI or a memory that is missing, 64-bit or larger than the limit.
    pub fn new(
        config: EmulatorConfig,
        emulator: &[u8],
        store: StoreHandle<D>,
        images: Arc<dyn ImageStorage>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, WasmSandboxError> {
        let mut wasm = Config::new();
        wasm.consume_fuel(true);
        wasm.epoch_interruption(true);
        wasm.wasm_memory64(false);
        let engine = Engine::new(&wasm).map_err(|e| WasmSandboxError::EngineInit(e.to_string()))?;
        let module = Module::new(&engine, emulator)
            .map_err(|e| WasmSandboxError::CompileFailed(e.to_string()))?;

        check_exports(&module, config.max_memory_bytes)?;
        let emulator = linker(&engine)?
            .instantiate_pre(&module)
            .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

        Ok(Self {
            engine,
            emulator,
            config,
            store,
            images,
            clock,
        })
    }
}

fn check_exports(module: &Module, max_memory_bytes: usize) -> Result<(), WasmSandboxError> {
    let Some(ExternType::Memory(memory)) = module.get_export("memory") else {
        return Err(WasmSandboxError::InstantiateFailed(
            "the emulator must export its memory as 'memory'".into(),
        ));
    };
    if memory.is_64() || memory.minimum().saturating_mul(WASM_PAGE) > max_memory_bytes as u64 {
        return Err(WasmSandboxError::InstantiateFailed(format!(
            "the emulator's memory must be 32-bit and start within {max_memory_bytes} bytes"
        )));
    }
    let entry_ok = matches!(
        module.get_export(EMULATOR_ENTRY),
        Some(ExternType::Func(f))
            if f.params().len() == 0
                && f.results().len() == 1
                && matches!(f.results().next(), Some(ValType::I32))
    );
    if entry_ok {
        Ok(())
    } else {
        Err(WasmSandboxError::EntryNotFound(EMULATOR_ENTRY.into()))
    }
}

/// The exported memory and the bounds-checked range `ptr..ptr + len` within it.
fn guest_range<D: StateDomain>(
    caller: &mut Caller<'_, EmulatorState<D>>,
    ptr: i32,
    len: usize,
) -> Option<(wasmtime::Memory, Range<usize>)> {
    let memory = caller.get_export("memory").and_then(Extern::into_memory)?;
    // Pointers are unsigned 32-bit: a large emulator uses addresses above 2 GiB.
    let start = ptr as u32 as usize;
    let end = start.checked_add(len)?;
    (end <= memory.data_size(&*caller)).then_some((memory, start..end))
}

fn read_guest<D: StateDomain>(
    caller: &mut Caller<'_, EmulatorState<D>>,
    ptr: i32,
    len: usize,
) -> Option<Vec<u8>> {
    let (memory, range) = guest_range(caller, ptr, len)?;
    Some(memory.data(&*caller)[range].to_vec())
}

fn part_size(machine: &Machine, part: i32, index: i32) -> i64 {
    machine
        .parts
        .get(&(part, index))
        .and_then(|p| i64::try_from(p.size()).ok())
        .unwrap_or(-1)
}

fn part_read<D: StateDomain>(
    mut caller: Caller<'_, EmulatorState<D>>,
    part: i32,
    index: i32,
    offset: i64,
    ptr: i32,
    len: i32,
) -> i32 {
    let (Ok(offset), Ok(len)) = (u64::try_from(offset), usize::try_from(len)) else {
        return HOST_RC_MEMORY_OOB;
    };
    let Some(size) = caller
        .data()
        .machine
        .parts
        .get(&(part, index))
        .map(Part::size)
    else {
        return HOST_RC_PARSE_ERROR;
    };
    let left = size.saturating_sub(offset);
    let n = usize::try_from(left).map_or(len, |left| len.min(left));
    let Some((memory, range)) = guest_range(&mut caller, ptr, n) else {
        return HOST_RC_MEMORY_OOB;
    };
    if n > 0 {
        let (data, state) = memory.data_and_store_mut(&mut caller);
        let read = state.machine.parts[&(part, index)].read_at(offset, &mut data[range]);
        if let Err(reason) = read {
            state
                .console
                .push(format!("[penumbra] cannot read the image: {reason}\n").as_bytes());
            return HOST_RC_INTERNAL_ERROR;
        }
    }
    // `len` came from a non-negative i32, so `n` fits.
    n as i32
}

fn console_write<D: StateDomain>(
    mut caller: Caller<'_, EmulatorState<D>>,
    ptr: i32,
    len: i32,
) -> i32 {
    let Ok(len) = usize::try_from(len) else {
        return HOST_RC_MEMORY_OOB;
    };
    let Some((memory, range)) = guest_range(&mut caller, ptr, len) else {
        return HOST_RC_MEMORY_OOB;
    };
    let (data, state) = memory.data_and_store_mut(&mut caller);
    state.console.push(&data[range]);
    HOST_RC_OK
}

fn guest_call<D: StateDomain>(mut caller: Caller<'_, EmulatorState<D>>, ptr: i32, len: i32) -> i32 {
    let Ok(len) = usize::try_from(len) else {
        return HOST_RC_MEMORY_OOB;
    };
    if len > MAX_MESSAGE_BYTES {
        return HOST_RC_PARSE_ERROR;
    }
    let Some(request) = read_guest(&mut caller, ptr, len) else {
        return HOST_RC_MEMORY_OOB;
    };
    let rt = caller.data().rt.clone();
    let state = caller.data_mut();
    state.reply = rt.block_on(state.proxy.handle(&request));
    // A reply too large to describe is dropped rather than truncated.
    i32::try_from(state.reply.len()).unwrap_or(HOST_RC_PARSE_ERROR)
}

fn guest_reply<D: StateDomain>(
    mut caller: Caller<'_, EmulatorState<D>>,
    ptr: i32,
    cap: i32,
) -> i32 {
    let n = caller.data().reply.len();
    if usize::try_from(cap).map_or(true, |cap| n > cap) {
        return HOST_RC_MEMORY_OOB;
    }
    let Some((memory, range)) = guest_range(&mut caller, ptr, n) else {
        return HOST_RC_MEMORY_OOB;
    };
    let (data, state) = memory.data_and_store_mut(&mut caller);
    data[range].copy_from_slice(&state.reply);
    i32::try_from(n).unwrap_or(HOST_RC_PARSE_ERROR)
}

fn linker<D: StateDomain>(engine: &Engine) -> Result<Linker<EmulatorState<D>>, WasmSandboxError> {
    let failed = |e: wasmtime::Error| WasmSandboxError::InstantiateFailed(e.to_string());
    let mut linker: Linker<EmulatorState<D>> = Linker::new(engine);
    let module = EMULATOR_IMPORT_MODULE;
    linker
        .func_wrap(
            module,
            "memory_mib",
            |caller: Caller<'_, EmulatorState<D>>| -> i32 {
                // Bounded by the manifest's limits, so it fits.
                caller.data().machine.memory_mib as i32
            },
        )
        .map_err(failed)?;
    linker
        .func_wrap(
            module,
            "part_size",
            |caller: Caller<'_, EmulatorState<D>>, part: i32, index: i32| -> i64 {
                part_size(&caller.data().machine, part, index)
            },
        )
        .map_err(failed)?;
    linker
        .func_wrap(module, "part_read", part_read::<D>)
        .map_err(failed)?;
    linker
        .func_wrap(module, "console_write", console_write::<D>)
        .map_err(failed)?;
    linker
        .func_wrap(module, "guest_call", guest_call::<D>)
        .map_err(failed)?;
    linker
        .func_wrap(module, "guest_reply", guest_reply::<D>)
        .map_err(failed)?;
    linker
        .func_wrap(
            module,
            "clock_now_ms",
            |caller: Caller<'_, EmulatorState<D>>| -> i64 {
                i64::try_from(caller.data().clock.now_ms()).unwrap_or(i64::MAX)
            },
        )
        .map_err(failed)?;
    Ok(linker)
}

impl<D: StateDomain> SandboxBackend for EmulatedWasmBackend<D> {
    fn tier(&self) -> SandboxTier {
        SandboxTier::EmulatedWasm
    }

    fn availability(&self) -> TierAvailability {
        TierAvailability::Available
    }

    fn supported_formats(&self) -> &'static [ImageFormat] {
        FORMATS
    }

    fn start(
        &self,
        spec: SandboxSpec,
    ) -> BoxFuture<'_, Result<Box<dyn SandboxSession>, SandboxError>> {
        Box::pin(async move {
            let SandboxSpec {
                image,
                agent_id,
                token,
                initial_branch,
                limits,
                entry: _,
                vfs,
                network,
            } = spec;
            if image.format != ImageFormat::DiskImage {
                return Err(SandboxError::UnsupportedImage {
                    tier: SandboxTier::EmulatedWasm,
                    format: image.format,
                });
            }
            // Refused rather than ignored, so no caller believes something is attached.
            if vfs.is_some() {
                return Err(SandboxError::Backend(
                    "the emulator tier cannot attach a VFS view yet".into(),
                ));
            }
            if network.is_some_and(|n| !n.allowed_hosts.is_empty()) {
                return Err(SandboxError::Backend(
                    "the emulator tier has no network egress yet".into(),
                ));
            }
            let manifest = ImageManifest::parse(&image.bytes)?;
            if manifest.vcpus != 1 {
                return Err(SandboxError::ImageRejected(
                    "the emulator tier emulates one CPU".into(),
                ));
            }
            let machine = Machine::open(manifest, self.images.as_ref())?;
            let gateway = McpGateway::new(agent_id, token, initial_branch, self.store.clone());
            Ok(Box::new(EmulatorSession {
                engine: self.engine.clone(),
                emulator: self.emulator.clone(),
                config: self.config,
                fuel: limits.cpu_budget,
                machine,
                clock: self.clock.clone(),
                proxy: GuestProxy::new(gateway),
                console: Arc::default(),
            }) as Box<dyn SandboxSession>)
        })
    }
}

struct EmulatorSession<D: StateDomain> {
    engine: Engine,
    emulator: InstancePre<EmulatorState<D>>,
    config: EmulatorConfig,
    fuel: u64,
    machine: Machine,
    clock: Arc<dyn Clock>,
    proxy: GuestProxy<D>,
    console: Arc<Console>,
}

impl<D: StateDomain> std::fmt::Debug for EmulatorSession<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The proxy holds the token; never print it.
        f.debug_struct("EmulatorSession")
            .field("config", &self.config)
            .field("fuel", &self.fuel)
            .finish_non_exhaustive()
    }
}

/// Advances the engine's epoch while a session runs, so that its deadline callback is consulted.
/// Dropping it stops the thread.
struct Ticker {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(engine: Engine) -> Result<Self, SandboxError> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("penumbra-emu-tick".into())
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    thread::park_timeout(TICK);
                    engine.increment_epoch();
                }
            })
            .map_err(|e| SandboxError::Backend(format!("cannot start the deadline timer: {e}")))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // The thread only sleeps and ticks; there is no result to lose.
            let _ = thread.join();
        }
    }
}

/// Tells the blocking worker to stop when the caller drops the session's future.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl<D: StateDomain> EmulatorSession<D> {
    fn run_blocking(
        self,
        rt: tokio::runtime::Handle,
        cancelled: Arc<AtomicBool>,
    ) -> Result<SandboxReport, SandboxError> {
        let Self {
            engine,
            emulator,
            config,
            fuel,
            machine,
            clock,
            proxy,
            console,
        } = self;
        let limits = StoreLimitsBuilder::new()
            .memory_size(config.max_memory_bytes)
            .memories(1)
            .tables(MAX_TABLES)
            .table_elements(MAX_TABLE_ELEMENTS)
            .instances(1)
            .build();
        let mut store = Store::new(
            &engine,
            EmulatorState {
                proxy,
                rt,
                machine,
                clock,
                console: console.clone(),
                reply: Vec::new(),
                limits,
            },
        );
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(fuel)
            .map_err(|e| SandboxError::Backend(e.to_string()))?;

        let started = Instant::now();
        let max_wall_time = config.max_wall_time;
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |_| {
            if cancelled.load(Ordering::Relaxed) || started.elapsed() >= max_wall_time {
                Err(Trap::Interrupt.into())
            } else {
                Ok(UpdateDeadline::Continue(1))
            }
        });
        let _ticker = Ticker::start(engine.clone())?;

        let map_trap = |err: wasmtime::Error| match err.downcast_ref::<Trap>() {
            Some(Trap::OutOfFuel) => SandboxError::OutOfCpuBudget { limit: fuel },
            Some(Trap::Interrupt) => SandboxError::DeadlineExceeded {
                limit_ms: u64::try_from(max_wall_time.as_millis()).unwrap_or(u64::MAX),
            },
            _ => SandboxError::GuestTrapped(format!("{err:#}")),
        };
        let instance = emulator.instantiate(&mut store).map_err(map_trap)?;
        let run = instance
            .get_typed_func::<(), i32>(&mut store, EMULATOR_ENTRY)
            .map_err(|e| SandboxError::ImageRejected(e.to_string()))?;
        let return_code = run.call(&mut store, ()).map_err(map_trap)?;

        let cpu_consumed = fuel.saturating_sub(store.get_fuel().unwrap_or(0));
        let state = store.into_data();
        let gateway = state.proxy.gateway();
        Ok(SandboxReport {
            tier: SandboxTier::EmulatedWasm,
            outcome: if return_code == 0 {
                Ok(())
            } else {
                Err(format!("the emulator exited with status {return_code}"))
            },
            return_code: Some(return_code),
            cpu_budget: fuel,
            cpu_consumed,
            active_branch: gateway.active_branch(),
            dispatched_count: gateway.dispatched_count(),
            last_response_json: gateway
                .last_outcome_json()
                .and_then(|s| serde_json::from_str(s).ok()),
            console: Some(console.snapshot()),
        })
    }
}

impl<D: StateDomain> SandboxSession for EmulatorSession<D> {
    fn tier(&self) -> SandboxTier {
        SandboxTier::EmulatedWasm
    }

    fn console(&self) -> Option<ConsoleHandle> {
        Some(self.console.clone())
    }

    fn run(self: Box<Self>) -> BoxFuture<'static, Result<SandboxReport, SandboxError>> {
        Box::pin(async move {
            let cancelled = Arc::new(AtomicBool::new(false));
            let _cancel = CancelOnDrop(cancelled.clone());
            let rt = tokio::runtime::Handle::current();
            let session = *self;
            tokio::task::spawn_blocking(move || session.run_blocking(rt, cancelled))
                .await
                .map_err(|e| SandboxError::Backend(format!("emulator worker failed: {e}")))?
        })
    }
}
