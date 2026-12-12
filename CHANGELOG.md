# Changelog

## [0.2.0](https://github.com/takumi-mr/Penumbra/compare/v0.1.0...v0.2.0) (2026-12-12)


### ⚠ BREAKING CHANGES

* **shell:** compose_workspace and the compositor's workspace methods take a WorkspaceFrame, and MiniAppWorkspace::spawn_demo no longer returns the store task handles.
* **store:** ShadowBranch gains a contributors field, StoreError gains NotBranchOwner, and separately issued tokens can no longer share a branch.
* **wasm:** packed emulator images and emulator modules built for host ABI version 1 no longer work. penumbrad registers the emulator tier only with both --emulator-module and --vm-images. MicroVmManifest is replaced by
* **platform:** penumbra_hal::input::LibinputSource and the --seat option are removed; KmsOptions.seat becomes input_devices.
* **penumbrad:** the sync protocol version is now 2, and EdgeSync::connect and CloudListener::accept require D: ReplicaBulk.
* **sync:** the sync protocol version is now 2, and EdgeSync::connect and CloudListener::accept require D: ReplicaBulk.
* **sync:** the sync protocol version is now 2, and EdgeSync::connect and CloudListener::accept require D: ReplicaBulk.
* **net:** ApprovalConsoleServer::bind, run_console_client, GatewayConfig, EdgeSync::connect, EdgeSync::rebind and
* **store:** CapabilityAuthority::new/new_ephemeral, HlcTimestamp, BranchId/EffectId constructors, McpReadView::new and ApprovalConsoleServer::generate_ephemeral_token take injected time or entropy; penumbra_capability::current_time_ms is removed.
* **core:** CapabilityAuthority::new/new_ephemeral, HlcTimestamp, BranchId/EffectId constructors, McpReadView::new and ApprovalConsoleServer::generate_ephemeral_token take injected time or entropy; penumbra_capability::current_time_ms is removed.
* **store:** approve_branch now fails with StoreError::AttestationRequired for branches with a pending irreversible effect, and spawn / spawn_with_policy register no signing devices. MiniAppRuntime::spawn_demo and run_mini_app_window take an optional signer.
* **store:** the os_core_runtime crate no longer exists; use the extracted crates directly and run the daemon with `-p penumbrad`.
* **macros:** crates expanding these macros must depend on penumbra_core directly or pass `core = <path>`; `runtime = ...` no longer redirects core type paths.
* **store:** StateDomain no longer declares execute_effect; domains run by OsCoreStore must implement EffectExecutor in a separate impl block.

### Features

* add a microVM demo to penumbrad ([#102](https://github.com/takumi-mr/Penumbra/issues/102)) ([3fb191b](https://github.com/takumi-mr/Penumbra/commit/3fb191b22f37bd23a5ebcf88f26b4c2524681bdb))
* add a TPM 2.0 approval signer for Linux ([#106](https://github.com/takumi-mr/Penumbra/issues/106)) ([6df0137](https://github.com/takumi-mr/Penumbra/commit/6df01378d575faad2480f697ff5fe9d744cc5846))
* add a vfkit driver for the microVM tier on macOS ([#104](https://github.com/takumi-mr/Penumbra/issues/104)) ([52759f5](https://github.com/takumi-mr/Penumbra/commit/52759f56f3ca98dce011ee4aab918d7e556f7498))
* **capability:** add dynamic risk escalation and approval policy ([#3](https://github.com/takumi-mr/Penumbra/issues/3)) ([9b04846](https://github.com/takumi-mr/Penumbra/commit/9b048463ae2240e17d5f699b12ed1398af8363ad))
* **capability:** sign approvals with a Windows Hello key ([#105](https://github.com/takumi-mr/Penumbra/issues/105)) ([e55b111](https://github.com/takumi-mr/Penumbra/commit/e55b111b303f2ae505e5bd28858fe1e1df0fd8b2))
* **capability:** sign approvals with an Apple Secure Enclave key ([#100](https://github.com/takumi-mr/Penumbra/issues/100)) ([191c69a](https://github.com/takumi-mr/Penumbra/commit/191c69afdf063ba2ec479c07b692531ca09bd924))
* **compositor:** add 3-layer Scene IR builder with Secure Chrome enforcement ([#8](https://github.com/takumi-mr/Penumbra/issues/8)) ([ba99c8b](https://github.com/takumi-mr/Penumbra/commit/ba99c8b9305aea6ad1cadc214ea658a797b7bda6))
* **compositor:** add headless GPU frame snapshot regression tests and lavapipe CI ([#21](https://github.com/takumi-mr/Penumbra/issues/21)) ([0b2802b](https://github.com/takumi-mr/Penumbra/commit/0b2802b6467aaf84551e0c442418c02bade1ae2e))
* **compositor:** add interactive winit+wgpu 3-layer compositor mini-app with Secure Chrome click approval ([#19](https://github.com/takumi-mr/Penumbra/issues/19)) ([3ecdb53](https://github.com/takumi-mr/Penumbra/commit/3ecdb5381ef5c9e9ce2716d301d27d7d67031bd6))
* **compositor:** add Taffy retained layout engine with dirty updates and hit testing ([#6](https://github.com/takumi-mr/Penumbra/issues/6)) ([b5494d4](https://github.com/takumi-mr/Penumbra/commit/b5494d450f7a8661b25b68e666ff751e5641ad17))
* **compositor:** add wgpu 3-layer instanced compositor and WGSL shader ([#9](https://github.com/takumi-mr/Penumbra/issues/9)) ([584ee5d](https://github.com/takumi-mr/Penumbra/commit/584ee5ddcc554ffabc608d67b6bed49f9affab72))
* **compositor:** draw button labels and a status line with a bitmap font ([#98](https://github.com/takumi-mr/Penumbra/issues/98)) ([75f24c0](https://github.com/takumi-mr/Penumbra/commit/75f24c03a85451c52f2e403485fde6d4f139695f))
* **compositor:** drive DRM/KMS output and libinput physical input (ADR-0042) ([#38](https://github.com/takumi-mr/Penumbra/issues/38)) ([cd74eac](https://github.com/takumi-mr/Penumbra/commit/cd74eac32800a5422a9c52a1215d2206aeec16c7))
* detect macOS and Windows hypervisors through system tools ([#101](https://github.com/takumi-mr/Penumbra/issues/101)) ([4ee5b08](https://github.com/takumi-mr/Penumbra/commit/4ee5b08f252492062cc408115cfc8c991c80e9b6))
* **ipc:** zero-copy Cap'n Proto IPC on a shared-memory ring (ADR-0054) ([#50](https://github.com/takumi-mr/Penumbra/issues/50)) ([934bc89](https://github.com/takumi-mr/Penumbra/commit/934bc89ea2d17b2c26e64813e01001d03348bdeb))
* **lockdown:** add a seccomp allowlist for the PID 1 image ([#86](https://github.com/takumi-mr/Penumbra/issues/86)) ([bf0d425](https://github.com/takumi-mr/Penumbra/commit/bf0d425f06a30bc2efd73d5c184e341b230c59bd))
* **lockdown:** restrict TCP bind and connect to allowed ports with Landlock ABI v4 ([#85](https://github.com/takumi-mr/Penumbra/issues/85)) ([1b9756a](https://github.com/takumi-mr/Penumbra/commit/1b9756a96f96c14598699183fff6524b34715076))
* **macros:** implement #[ui_component] 4-stage compile pipeline with Computed DAG and Dual Projection ([#17](https://github.com/takumi-mr/Penumbra/issues/17)) ([e4b618d](https://github.com/takumi-mr/Penumbra/commit/e4b618d659b809cb7dbadd3f910a85470154e9e1))
* **mcp:** add interactive CLI approval console for live ShadowBranch review ([#5](https://github.com/takumi-mr/Penumbra/issues/5)) ([a7d1444](https://github.com/takumi-mr/Penumbra/commit/a7d14449b400fbc0e2e0809cc4078f4a714b4aa7))
* **mcp:** add local SLM offload router for single-capability exploration and syntax checks ([#60](https://github.com/takumi-mr/Penumbra/issues/60)) ([ced55c7](https://github.com/takumi-mr/Penumbra/commit/ced55c79cf34050fa78832b1191a2be6b8d65a89))
* **net:** add Semantic L7 Gateway with TLS termination and .proto-to-MCP projection ([#24](https://github.com/takumi-mr/Penumbra/issues/24)) ([15a4080](https://github.com/takumi-mr/Penumbra/commit/15a4080b6497fc3968aa69896c8a242672a858a2))
* **net:** add StateSyncService over QUIC streams (ADR-0045) ([#41](https://github.com/takumi-mr/Penumbra/issues/41)) ([28d7da7](https://github.com/takumi-mr/Penumbra/commit/28d7da714b6d1ee43710ab17190f40b2ff88d90f))
* **penumbrad:** run edge-cloud sync with a persistent node identity (ADR-0053) ([#49](https://github.com/takumi-mr/Penumbra/issues/49)) ([590e44f](https://github.com/takumi-mr/Penumbra/commit/590e44ff869d79ce5f0576fbf94e706de5a3abe6))
* **platform:** add penumbra_sys_abi and its host backend in penumbra_hal (ADR-0055) ([#51](https://github.com/takumi-mr/Penumbra/issues/51)) ([b0d6181](https://github.com/takumi-mr/Penumbra/commit/b0d6181d3ccd79de7024ee717a4f635eb2f3bca6))
* **platform:** build a headless PID 1 image with Nix and boot it in QEMU (ADR-0046) ([#42](https://github.com/takumi-mr/Penumbra/issues/42)) ([14474e4](https://github.com/takumi-mr/Penumbra/commit/14474e498585b60960c5fd2ed985fa081498333b))
* **platform:** cross-process channels and shared memory on Linux (ADR-0057) ([#53](https://github.com/takumi-mr/Penumbra/issues/53)) ([4529ec4](https://github.com/takumi-mr/Penumbra/commit/4529ec4032296d07860d5092067c56a285bb1ec5))
* **platform:** display and input as device capabilities, input via evdev (ADR-0056) ([#52](https://github.com/takumi-mr/Penumbra/issues/52)) ([e95af84](https://github.com/takumi-mr/Penumbra/commit/e95af84b77fba06d8b9aa46ee4555012d4063dd7))
* **platform:** lock down host syscalls with Landlock and seccomp (ADR-0040) ([#36](https://github.com/takumi-mr/Penumbra/issues/36)) ([cf692ae](https://github.com/takumi-mr/Penumbra/commit/cf692ae18bfd8b262523470434611201bcf53570))
* **platform:** lock down the DRM/KMS session (ADR-0043) ([#39](https://github.com/takumi-mr/Penumbra/issues/39)) ([48a762b](https://github.com/takumi-mr/Penumbra/commit/48a762bf3df9ed351603d951b6fd44cda8109492))
* **sandbox:** add spec handles, wire version 1, unified core-module gateway, and penumbrad registry wiring ([#76](https://github.com/takumi-mr/Penumbra/issues/76)) ([5373234](https://github.com/takumi-mr/Penumbra/commit/5373234715fd8a32eda4f061c8edf9ba892e1299))
* **sandbox:** probe KVM before the lockdown and hold the device (ADR-0065) ([#65](https://github.com/takumi-mr/Penumbra/issues/65)) ([0e5c4da](https://github.com/takumi-mr/Penumbra/commit/0e5c4dadc517dcb7262dd423cbbf5ace21982710))
* **sandbox:** sync binary files and large trees incrementally between guest and VFS ([#84](https://github.com/takumi-mr/Penumbra/issues/84)) ([060401e](https://github.com/takumi-mr/Penumbra/commit/060401e0d9211b481fa595d2a3f1cc710a9e2e31))
* **shell:** launch, close and restart apps from the workspace screen ([#115](https://github.com/takumi-mr/Penumbra/issues/115)) ([80592c8](https://github.com/takumi-mr/Penumbra/commit/80592c84066ad4b066c4e296ed968fc1f3dd84af))
* **shell:** run several apps side by side as cards on one screen ([#99](https://github.com/takumi-mr/Penumbra/issues/99)) ([1bb1936](https://github.com/takumi-mr/Penumbra/commit/1bb19368c22bddf7af543dc1e3cc76849cfbcfac))
* **shell:** show a boot screen before the mini app ([#97](https://github.com/takumi-mr/Penumbra/issues/97)) ([8095739](https://github.com/takumi-mr/Penumbra/commit/80957395de6409590dfe8174ee6e661d2f290d13))
* **store:** add a store-side approval acceptance policy ([#88](https://github.com/takumi-mr/Penumbra/issues/88)) ([8e00e01](https://github.com/takumi-mr/Penumbra/commit/8e00e01d165e752f70434c21c689f835440302d9))
* **store:** add multi-domain Saga coordinator with shadow staging and reverse compensation ([#61](https://github.com/takumi-mr/Penumbra/issues/61)) ([3b6471a](https://github.com/takumi-mr/Penumbra/commit/3b6471ad67f66c55bab017f155d15aff952109ef))
* **store:** add TenantRegistry for per-user OsCoreStore isolation (ADR-0036) ([#33](https://github.com/takumi-mr/Penumbra/issues/33)) ([cd9ee49](https://github.com/takumi-mr/Penumbra/commit/cd9ee49142dec6ac328fe6aad8105a167a36d4af))
* **store:** add typed approval proofs and approval provenance records ([#87](https://github.com/takumi-mr/Penumbra/issues/87)) ([ccb4dca](https://github.com/takumi-mr/Penumbra/commit/ccb4dcae10b896f2801bbbded687f89cfa6e462d))
* **store:** add VFS in-memory CoW overlay with three-way merge on rebase ([#20](https://github.com/takumi-mr/Penumbra/issues/20)) ([e5466ae](https://github.com/takumi-mr/Penumbra/commit/e5466ae830d9d70c42e886b4c29e103145790e16))
* **store:** merkle diff verification and HLC-based conflict resolution ([#58](https://github.com/takumi-mr/Penumbra/issues/58)) ([d3ea66a](https://github.com/takumi-mr/Penumbra/commit/d3ea66aa183725ca0a4c8c1fe7156738a219207e))
* **store:** record every branch approval and rejection in a decision ledger ([#91](https://github.com/takumi-mr/Penumbra/issues/91)) ([61d0509](https://github.com/takumi-mr/Penumbra/commit/61d0509a9db8e5e65c96152d708d2c96db16eea3))
* **store:** replicate Main from an edge primary as an HLC-stamped log (ADR-0044) ([#40](https://github.com/takumi-mr/Penumbra/issues/40)) ([9163666](https://github.com/takumi-mr/Penumbra/commit/9163666454c31e32d46378cddc949536cdc5eeaf))
* **store:** require a device signature to commit irreversible effects (ADR-0041) ([#37](https://github.com/takumi-mr/Penumbra/issues/37)) ([bbdb66d](https://github.com/takumi-mr/Penumbra/commit/bbdb66dad417e13190d9dcd8df6fe59547fa8103))
* **sync:** keep sync links alive and reconnect them automatically (ADR-0052) ([#48](https://github.com/takumi-mr/Penumbra/issues/48)) ([edb8e9b](https://github.com/takumi-mr/Penumbra/commit/edb8e9ba070230f2dbc0fba16e728c6caf2a8507))
* **sync:** replicate the VFS with its blobs in snapshots (ADR-0051) ([#47](https://github.com/takumi-mr/Penumbra/issues/47)) ([aa13e74](https://github.com/takumi-mr/Penumbra/commit/aa13e740dfc518d430b0152cb31f7193c7146898))
* **vfs:** add Git export and import over a host-held remote capability ([#83](https://github.com/takumi-mr/Penumbra/issues/83)) ([fbc6c1a](https://github.com/takumi-mr/Penumbra/commit/fbc6c1adc5d44639615ffaf074078c36b7e4a096))
* **vfs:** add Main commit DAG history with approval commits and append-only restore ([#82](https://github.com/takumi-mr/Penumbra/issues/82)) ([f9f5f5b](https://github.com/takumi-mr/Penumbra/commit/f9f5f5bf3997fad869dde3ff08204dd6811020dd))
* **vfs:** add TOML/JSON/Markdown AST grammars and intra-function block merging ([#63](https://github.com/takumi-mr/Penumbra/issues/63)) ([0f21f80](https://github.com/takumi-mr/Penumbra/commit/0f21f80df39b5f5df5dcd9431619b4dd955632ab))
* **vfs:** add unreachable blob garbage collection (GcBlobs action) ([#29](https://github.com/takumi-mr/Penumbra/issues/29)) ([147feac](https://github.com/takumi-mr/Penumbra/commit/147feac8c0bb46c9fb4051b230c4d6b018b53a0a))
* **vfs:** merge Rust sources by syntax tree with Tree-sitter (ADR-0058) ([#54](https://github.com/takumi-mr/Penumbra/issues/54)) ([be2b658](https://github.com/takumi-mr/Penumbra/commit/be2b658bfb544570ffa62c1015568b6d507b7d86))
* **vfs:** turn VFS into a binary-safe SHA-256 Merkle directory tree ([#78](https://github.com/takumi-mr/Penumbra/issues/78)) ([04e2b2e](https://github.com/takumi-mr/Penumbra/commit/04e2b2ee76e8ee2fcccf1309953a47faba21431e))
* **wasm:** add microVM tier over a VMM-neutral interface with Firecracker (ADR-0067) ([#67](https://github.com/takumi-mr/Penumbra/issues/67)) ([94150c6](https://github.com/takumi-mr/Penumbra/commit/94150c66e6d148fadf45145c810a8058a27d2ba2))
* **wasm:** add SandboxBackend abstraction and PureWasm tier (ADR-0064) ([#64](https://github.com/takumi-mr/Penumbra/issues/64)) ([6e56a7f](https://github.com/takumi-mr/Penumbra/commit/6e56a7f4b8312317116bea2dfc8c34b7d2cc35e6))
* **wasm:** add tier-independent guest ABI with Cap'n Proto wire format (ADR-0066) ([#66](https://github.com/takumi-mr/Penumbra/issues/66)) ([1de7180](https://github.com/takumi-mr/Penumbra/commit/1de71805c0a8e57345a84d9526830b5bb5b92acc))
* **wasm:** give the emulated guest the host's clock ([#108](https://github.com/takumi-mr/Penumbra/issues/108)) ([fcfefd0](https://github.com/takumi-mr/Penumbra/commit/fcfefd03939a89e64eb890e2580493a6cbd913fd))
* **wasm:** host a deployment-supplied emulator as the EmulatedWasm tier ([#92](https://github.com/takumi-mr/Penumbra/issues/92)) ([706b0be](https://github.com/takumi-mr/Penumbra/commit/706b0beee1d6fdd2b61968c3dd29769b354c6eeb))
* **wasm:** port TinyEMU to the emulator tier and boot Linux on it ([#93](https://github.com/takumi-mr/Penumbra/issues/93)) ([b07f3c8](https://github.com/takumi-mr/Penumbra/commit/b07f3c81cebddc7e5c2c2ca750188b31e4f0ac59))
* **wasm:** reach the guest ABI from the emulated Linux over a console channel ([#95](https://github.com/takumi-mr/Penumbra/issues/95)) ([26bdb4d](https://github.com/takumi-mr/Penumbra/commit/26bdb4d35586498be709ba428b03dde78c41d97f))
* **wasm:** share one image manifest between the microVM and emulator tiers ([#107](https://github.com/takumi-mr/Penumbra/issues/107)) ([9831ab2](https://github.com/takumi-mr/Penumbra/commit/9831ab2f58f2f6ef17250455a5ef0d4a4b317156))
* **wasm:** support Wasm Component Model guests via WIT agent world ([#16](https://github.com/takumi-mr/Penumbra/issues/16)) ([f62176f](https://github.com/takumi-mr/Penumbra/commit/f62176f180f99331519b706db0acb866babae306))
* **wasm:** sync a VFS working copy into microVM guests (ADR-0068) ([#68](https://github.com/takumi-mr/Penumbra/issues/68)) ([c7cd75c](https://github.com/takumi-mr/Penumbra/commit/c7cd75c4067b94b0f600759557b46f84e7d7ff73))


### Bug Fixes

* **capability:** match trusted destinations only at a boundary ([#112](https://github.com/takumi-mr/Penumbra/issues/112)) ([25e2638](https://github.com/takumi-mr/Penumbra/commit/25e263866491b0929c6fe9e8662688f6a5c354d5))
* **compositor:** serialize GPU integration tests to avoid lavapipe SIGSEGV ([#34](https://github.com/takumi-mr/Penumbra/issues/34)) ([f176643](https://github.com/takumi-mr/Penumbra/commit/f176643c6f218afcd6e826fe023a6d90190b3192))
* **store:** bind a ShadowBranch to its token and refuse contributor approval ([#114](https://github.com/takumi-mr/Penumbra/issues/114)) ([af79613](https://github.com/takumi-mr/Penumbra/commit/af796136f800644c785c89b2ba833b3b8f2fb6e0))
* **store:** replace im with imbl to eliminate Stacked Borrows UB ([#7](https://github.com/takumi-mr/Penumbra/issues/7)) ([a134204](https://github.com/takumi-mr/Penumbra/commit/a1342042000d78f764e4efaed0a80e779a3dc85c))
* **wasm:** keep a failed sandbox session's console readable ([#94](https://github.com/takumi-mr/Penumbra/issues/94)) ([bca19f4](https://github.com/takumi-mr/Penumbra/commit/bca19f430fb871ffcfa989415eed82617552df99))
* **wasm:** refuse a network attachment the tier cannot provide ([#113](https://github.com/takumi-mr/Penumbra/issues/113)) ([82baa7c](https://github.com/takumi-mr/Penumbra/commit/82baa7c9f1a593e01e037998573e04842f29375b))


### Code Refactoring

* **core:** inject the clock and entropy instead of reading the OS (ADR-0048) ([#44](https://github.com/takumi-mr/Penumbra/issues/44)) ([a0d9121](https://github.com/takumi-mr/Penumbra/commit/a0d9121a3741142f24501ca19c89a21b5d013f01))
* **macros:** emit core types via ::penumbra_core with a core path override ([#25](https://github.com/takumi-mr/Penumbra/issues/25)) ([8df9ece](https://github.com/takumi-mr/Penumbra/commit/8df9ecea4d8678e4e35761b6d94caf527696564f))
* **net:** reach the network only through a granted transport (ADR-0050) ([#46](https://github.com/takumi-mr/Penumbra/issues/46)) ([24b8695](https://github.com/takumi-mr/Penumbra/commit/24b86958a1ab358ec2592c4ce4712fde7312b23c))
* **store:** reach host storage only through a granted capability (ADR-0049) ([#45](https://github.com/takumi-mr/Penumbra/issues/45)) ([0cb97d5](https://github.com/takumi-mr/Penumbra/commit/0cb97d5d43ca55bae8ba304c2adc37f11ccba1d8))
* **store:** replace the os_core_runtime facade with the penumbrad binary ([#31](https://github.com/takumi-mr/Penumbra/issues/31)) ([c8c1b41](https://github.com/takumi-mr/Penumbra/commit/c8c1b4185aa52e20879f77a24e3cfc09bbe8b937))
* **store:** split pure core into penumbra_capability and penumbra_core crates ([#23](https://github.com/takumi-mr/Penumbra/issues/23)) ([7f54aa7](https://github.com/takumi-mr/Penumbra/commit/7f54aa757fc3ee0c2698be998615f1404b73ce2a))
