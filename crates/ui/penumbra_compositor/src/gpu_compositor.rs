use penumbra_core::core_types::{Revision, StateDomain};
use penumbra_core::runtime_model::{BranchStatus, Snapshot};
use penumbra_scene::layout_engine::{HitTestResult, LayoutError, RetainedLayoutEngine};
use penumbra_scene::scene_ir::{
    QUAD_INSTANCE_BYTE_SIZE, QuadInstance, SceneError, SceneFrame, SceneIrBuilder,
};
use penumbra_scene::text::approval_target_text;
use penumbra_scene::workspace::{
    WorkspaceError, WorkspaceFrame, approval_owner, compose_workspace,
};
use penumbra_store::workers::McpReadView;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::oneshot;

/// 複数のアプリの画面では、Dirty 追跡のリビジョンを固定し、変化は呼び出し側の
/// フィンガープリントだけで判定する（アプリごとのリビジョンはそこへ畳み込まれる）。
const WORKSPACE_REVISION: Revision = Revision(0);

/// `GpuCompositor` が返すエラー型。
#[derive(Debug, Error)]
pub enum CompositorError {
    #[error("no compatible wgpu adapter available (neither hardware nor fallback)")]
    NoAdapterAvailable,
    #[error("failed to request wgpu device: {0}")]
    DeviceRequest(String),
    #[error("failed to create wgpu surface: {0}")]
    SurfaceCreation(String),
    #[error("failed to acquire surface texture: {0}")]
    SurfaceAcquire(String),
    #[error("winit window error: {0}")]
    Window(String),
    #[error("invalid render target size ({width}x{height})")]
    InvalidTargetSize { width: u32, height: u32 },
    #[error("failed to read back rendered frame buffer: {0}")]
    BufferReadback(String),
    #[error("layout error: {0}")]
    Layout(#[from] LayoutError),
    #[error("scene IR error: {0}")]
    Scene(#[from] SceneError),
    #[error("workspace error: {0}")]
    Workspace(#[from] WorkspaceError),
}

/// コンポジタのフレーム描画・スキップ統計。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositorStats {
    pub frames_rendered: u64,
    pub frames_skipped_clean: u64,
    pub last_instance_count: usize,
    pub last_revision: u64,
}

/// 状態リビジョン・`ShadowBranch` フィンガープリント・ビューポートの変化を追跡し、
/// 未変更フレームの GPU 再描画をスキップする純粋な Dirty フレームトラッカー。
#[derive(Debug, Clone, Default)]
pub struct DirtyFrameTracker {
    last_revision: Option<Revision>,
    last_shadow_fingerprint: u64,
    last_viewport: Option<(u32, u32)>,
    stats: CompositorStats,
}

impl DirtyFrameTracker {
    /// 与えられた状態が直前の描画済みフレームから変化しており、再描画が必要かを判定する。
    pub fn needs_render(
        &self,
        revision: Revision,
        shadow_fingerprint: u64,
        viewport: (u32, u32),
    ) -> bool {
        self.last_revision != Some(revision)
            || self.last_shadow_fingerprint != shadow_fingerprint
            || self.last_viewport != Some(viewport)
    }

    /// 変更なしのフレームをスキップした回数を記録する。
    pub fn record_skipped(&mut self) {
        self.stats.frames_skipped_clean = self.stats.frames_skipped_clean.saturating_add(1);
    }

    /// 描画完了後に最新の描画状態と統計を更新する。
    pub fn record_rendered(
        &mut self,
        revision: Revision,
        shadow_fingerprint: u64,
        viewport: (u32, u32),
        instance_count: usize,
    ) {
        self.last_revision = Some(revision);
        self.last_shadow_fingerprint = shadow_fingerprint;
        self.last_viewport = Some(viewport);
        self.stats.frames_rendered = self.stats.frames_rendered.saturating_add(1);
        self.stats.last_instance_count = instance_count;
        self.stats.last_revision = revision.0;
    }

    pub fn stats(&self) -> CompositorStats {
        self.stats
    }

    /// `Snapshot` 内の全 `ShadowBranch` 状態を決定論的な 64bit フィンガープリントへ畳み込む。
    pub fn compute_shadow_fingerprint<D: StateDomain>(snap: &Snapshot<D>) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, v: u64| {
            *h ^= v;
            *h = h.wrapping_mul(0x0100_0000_01b3);
        };

        mix(&mut hash, snap.shadow_branches.len() as u64);
        for (bid, branch) in &snap.shadow_branches {
            let (hi, lo) = bid.0.as_u64_pair();
            mix(&mut hash, hi);
            mix(&mut hash, lo);
            mix(&mut hash, branch.base_revision.0);
            mix(&mut hash, branch.action_log.len() as u64);
            mix(&mut hash, branch.diff.entries.len() as u64);
            let status_code = match branch.status {
                BranchStatus::Active => 1,
                BranchStatus::AwaitingApproval => 2,
                BranchStatus::Committed => 3,
                BranchStatus::Rejected => 4,
                BranchStatus::Conflicted { .. } => 5,
            };
            mix(&mut hash, status_code);
        }
        hash
    }
}

/// オフスクリーン `wgpu` レンダーターゲットから読み戻した RGBA8 フレームバッファ。
#[derive(Debug, Clone)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba_pixels: Vec<u8>,
    pub instance_count: usize,
    pub secure_chrome_active: bool,
}

impl RenderedFrame {
    /// 指定ピクセル `(x, y)` の `[r, g, b, a]` 値を取得する。
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let slice = self.rgba_pixels.get(idx..idx + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }
}

/// 第4層・Stage 3：`wgpu` 抽象化 3 レイヤー Instanced コンポジタ（100% Safe Rust）。
/// - `Main UI`（Layer 0）・`Shadow Diff`（Layer 1）・`Secure Chrome`（Layer 2）を 1 回の Instanced Draw Call で合成
/// - `DirtyFrameTracker` により未変更フレームの GPU 描画をスキップ
/// - ヘッドレスオフスクリーン描画およびピクセルリードバックをサポート
pub struct GpuCompositor {
    adapter_info: wgpu::AdapterInfo,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    layout_engine: RetainedLayoutEngine,
    scene_builder: SceneIrBuilder,
    dirty_tracker: DirtyFrameTracker,
    /// 画面の下端に描く 1 行の状態表示（`set_status_line`）。
    status_line: Option<String>,
    /// 状態表示が前回の描画から変わったか。変わっていればストアの状態が同じでも描き直す。
    status_line_changed: bool,
}

impl std::fmt::Debug for GpuCompositor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuCompositor")
            .field("adapter", &self.adapter_info.name)
            .field("backend", &self.adapter_info.backend)
            .field("stats", &self.dirty_tracker.stats())
            .finish_non_exhaustive()
    }
}

impl GpuCompositor {
    /// 3 レイヤー Instanced Rendering 用の WGSL シェーダソース。
    pub const SHADER_WGSL: &'static str = include_str!("compositor.wgsl");

    /// ヘッドレス（オフスクリーン）環境向けの `GpuCompositor` を初期化する。
    /// ハードウェアアダプタが見つからない場合はソフトウェアフォールバックアダプタへ自動切替する。
    pub async fn new_headless() -> Result<Self, CompositorError> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let adapter = request_adapter_with_fallback(&instance, None).await?;
        Self::from_adapter_and_format(adapter, wgpu::TextureFormat::Rgba8Unorm).await
    }

    /// ウィンドウの `wgpu::Surface` へ直接描画する `GpuCompositor` と `SurfaceConfiguration` を初期化する。
    pub async fn new_for_surface(
        instance: &wgpu::Instance,
        surface: &wgpu::Surface<'_>,
        width: u32,
        height: u32,
    ) -> Result<(Self, wgpu::SurfaceConfiguration), CompositorError> {
        let adapter = request_adapter_with_fallback(instance, Some(surface)).await?;
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .or_else(|| caps.formats.first().copied())
            .ok_or(CompositorError::NoAdapterAvailable)?;
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::AutoVsync) {
            wgpu::PresentMode::AutoVsync
        } else {
            caps.present_modes
                .first()
                .copied()
                .unwrap_or(wgpu::PresentMode::Fifo)
        };

        let compositor = Self::from_adapter_and_format(adapter, format).await?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface.configure(&compositor.device, &config);
        Ok((compositor, config))
    }

    /// サーフェス解像度を安全に再設定する（最小 1x1 保証）。
    pub fn configure_surface(
        &self,
        surface: &wgpu::Surface<'_>,
        config: &mut wgpu::SurfaceConfiguration,
        width: u32,
        height: u32,
    ) {
        config.width = width.max(1);
        config.height = height.max(1);
        surface.configure(&self.device, config);
    }

    async fn from_adapter_and_format(
        adapter: wgpu::Adapter,
        target_format: wgpu::TextureFormat,
    ) -> Result<Self, CompositorError> {
        let adapter_info = adapter.get_info();
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default(), None)
            .await
            .map_err(|e| CompositorError::DeviceRequest(e.to_string()))?;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("penumbra_compositor_wgsl"),
            source: wgpu::ShaderSource::Wgsl(Self::SHADER_WGSL.into()),
        });

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("penumbra_viewport_uniform"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("penumbra_viewport_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("penumbra_viewport_bg"),
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("penumbra_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let instance_attributes = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 2,
                format: wgpu::VertexFormat::Uint32,
            },
            wgpu::VertexAttribute {
                offset: 36,
                shader_location: 3,
                format: wgpu::VertexFormat::Uint32,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 44,
                shader_location: 5,
                format: wgpu::VertexFormat::Float32,
            },
        ];

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("penumbra_3layer_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: QUAD_INSTANCE_BYTE_SIZE as wgpu::BufferAddress,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &instance_attributes,
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let initial_capacity = 64;
        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("penumbra_quad_instances"),
            size: (initial_capacity * QUAD_INSTANCE_BYTE_SIZE) as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            adapter_info,
            device,
            queue,
            pipeline,
            uniform_buffer,
            uniform_bind_group,
            instance_buffer,
            instance_capacity: initial_capacity,
            layout_engine: RetainedLayoutEngine::new(),
            scene_builder: SceneIrBuilder::default(),
            dirty_tracker: DirtyFrameTracker::default(),
            status_line: None,
            status_line_changed: false,
        })
    }

    pub fn adapter_info_summary(&self) -> String {
        format!(
            "{} ({:?}, {:?})",
            self.adapter_info.name, self.adapter_info.backend, self.adapter_info.device_type
        )
    }

    pub fn stats(&self) -> CompositorStats {
        self.dirty_tracker.stats()
    }

    pub fn layout_engine(&self) -> &RetainedLayoutEngine {
        &self.layout_engine
    }

    pub fn hit_test_interactive(&self, px: f32, py: f32) -> Option<HitTestResult> {
        self.layout_engine.hit_test_interactive(px, py)
    }

    fn ensure_instance_buffer_capacity(&mut self, required_instances: usize) {
        if required_instances <= self.instance_capacity {
            return;
        }
        let next_capacity = required_instances.next_power_of_two().max(64);
        self.instance_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("penumbra_quad_instances"),
            size: (next_capacity * QUAD_INSTANCE_BYTE_SIZE) as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.instance_capacity = next_capacity;
    }

    /// 画面の下端に描く 1 行の状態表示を設定する（`None` で消す）。`Secure Chrome` の承認待ちの間は描かない。
    /// 変わった場合は、ストアの状態が同じでも次の `*_from_read_view` で描き直す。
    pub fn set_status_line(&mut self, text: Option<String>) {
        if self.status_line != text {
            self.status_line = text;
            self.status_line_changed = true;
        }
    }

    /// ロックフリー `McpReadView` に対し、現在フレームの再描画が必要かを判定する。
    pub fn check_needs_render<D: StateDomain>(
        &self,
        view: &McpReadView<D>,
        width: u32,
        height: u32,
    ) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        let snap = view.snapshot();
        let shadow_fp = DirtyFrameTracker::compute_shadow_fingerprint(&snap);
        self.status_line_changed
            || self
                .dirty_tracker
                .needs_render(snap.revision, shadow_fp, (width, height))
    }

    /// 複数のアプリをまとめた画面（`present_workspace` / `render_workspace`）の再描画が必要かを判定する。
    /// `fingerprint` は呼び出し側がアプリ全体の状態から作る値（変われば描き直す）。
    pub fn workspace_needs_render(&self, fingerprint: u64, width: u32, height: u32) -> bool {
        width != 0
            && height != 0
            && (self.status_line_changed
                || self.dirty_tracker.needs_render(
                    WORKSPACE_REVISION,
                    fingerprint,
                    (width, height),
                ))
    }

    fn upload_frame_buffers(&mut self, frame: &SceneFrame) -> usize {
        let uniform_bytes = encode_viewport_uniform(frame.viewport_width, frame.viewport_height);
        self.queue
            .write_buffer(&self.uniform_buffer, 0, &uniform_bytes);

        let instance_count = frame.instance_count();
        if instance_count > 0 {
            self.ensure_instance_buffer_capacity(instance_count);
            let gpu_bytes = frame.to_gpu_bytes();
            self.queue
                .write_buffer(&self.instance_buffer, 0, &gpu_bytes);
        }
        instance_count
    }

    fn encode_frame_into_target(
        &self,
        instance_count: usize,
        target_view: &wgpu::TextureView,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("penumbra_3layer_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.06,
                        g: 0.08,
                        b: 0.11,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
        });

        if instance_count > 0 {
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
            // 3 レイヤー（Main + Shadow Diff + Secure Chrome）を 1 回の Instanced Draw Call で合成
            pass.draw(0..6, 0..instance_count as u32);
        }
    }

    fn build_scene_for_view<D: StateDomain>(
        &mut self,
        view: &McpReadView<D>,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<(Revision, u64, SceneFrame)>, CompositorError> {
        if width == 0 || height == 0 {
            return Err(CompositorError::InvalidTargetSize { width, height });
        }

        let snap = view.snapshot();
        let shadow_fp = DirtyFrameTracker::compute_shadow_fingerprint(&snap);
        let viewport = (width, height);

        if !force
            && !self.status_line_changed
            && !self
                .dirty_tracker
                .needs_render(snap.revision, shadow_fp, viewport)
        {
            self.dirty_tracker.record_skipped();
            return Ok(None);
        }

        let width_f32 = u16::try_from(width)
            .map(f32::from)
            .map_err(|_| CompositorError::InvalidTargetSize { width, height })?;
        let height_f32 = u16::try_from(height)
            .map(f32::from)
            .map_err(|_| CompositorError::InvalidTargetSize { width, height })?;

        let ir = view.project_view();
        self.layout_engine
            .sync_and_compute(&ir, width_f32, height_f32)?;

        let diff_count = snap.primary_shadow().map_or(0, |b| b.diff.entries.len());
        let mut scene = self.scene_builder.build_frame(
            self.layout_engine.computed_nodes(),
            width_f32,
            height_f32,
            snap.has_pending_approval(),
            diff_count,
        )?;
        if let Some(line) = &self.status_line {
            scene.add_status_line(line);
        }
        self.status_line_changed = false;

        Ok(Some((snap.revision, shadow_fp, scene)))
    }

    /// 複数のアプリの画面をカードとして並べたシーンを作る（ADR-0095）。変化がなく `force` でもなければ `None`。
    fn build_workspace_scene(
        &mut self,
        workspace: &WorkspaceFrame,
        fingerprint: u64,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<SceneFrame>, CompositorError> {
        if width == 0 || height == 0 {
            return Err(CompositorError::InvalidTargetSize { width, height });
        }
        if !force && !self.workspace_needs_render(fingerprint, width, height) {
            self.dirty_tracker.record_skipped();
            return Ok(None);
        }
        let width_f32 = u16::try_from(width)
            .map(f32::from)
            .map_err(|_| CompositorError::InvalidTargetSize { width, height })?;
        let height_f32 = u16::try_from(height)
            .map(f32::from)
            .map_err(|_| CompositorError::InvalidTargetSize { width, height })?;

        let ir = compose_workspace(workspace)?;
        let apps = &workspace.apps;
        self.layout_engine
            .sync_and_compute(&ir, width_f32, height_f32)?;
        let diff_count = apps.iter().map(|a| a.diff_count).sum();
        let mut scene = self.scene_builder.build_frame(
            self.layout_engine.computed_nodes(),
            width_f32,
            height_f32,
            approval_owner(apps).is_some(),
            diff_count,
        )?;
        // 複数のアプリが並ぶので、承認枠に対象のアプリ名を出す（名前はアプリを登録する側が付けたもの）
        if let (Some(owner), Some(gate)) = (
            approval_owner(apps),
            self.layout_engine.node_rect("kernel:secure_chrome"),
        ) {
            scene.add_approval_target(gate.rect, &approval_target_text(&owner.title));
        }
        if let Some(line) = &self.status_line {
            scene.add_status_line(line);
        }
        self.status_line_changed = false;
        Ok(Some(scene))
    }

    /// 複数のアプリの画面をオフスクリーンに描画する（ヘッドレス・KMS 用）。
    ///
    /// # Errors
    /// アプリの ID が不正・重複している場合や、レイアウト・描画に失敗した場合。
    pub async fn render_workspace(
        &mut self,
        workspace: &WorkspaceFrame,
        fingerprint: u64,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<RenderedFrame>, CompositorError> {
        let Some(scene) =
            self.build_workspace_scene(workspace, fingerprint, width, height, force)?
        else {
            return Ok(None);
        };
        let rendered = self.render_scene_headless(&scene).await?;
        self.dirty_tracker.record_rendered(
            WORKSPACE_REVISION,
            fingerprint,
            (width, height),
            scene.instance_count(),
        );
        Ok(Some(rendered))
    }

    /// 複数のアプリの画面をウィンドウサーフェスへ描画・表示する。
    ///
    /// # Errors
    /// [`Self::render_workspace`] と同じ場合と、サーフェスの取得に失敗した場合。
    pub fn present_workspace(
        &mut self,
        surface: &wgpu::Surface<'_>,
        workspace: &WorkspaceFrame,
        fingerprint: u64,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<usize>, CompositorError> {
        let Some(scene) =
            self.build_workspace_scene(workspace, fingerprint, width, height, force)?
        else {
            return Ok(None);
        };
        let instance_count = self.present_scene(surface, &scene)?;
        self.dirty_tracker.record_rendered(
            WORKSPACE_REVISION,
            fingerprint,
            (width, height),
            instance_count,
        );
        Ok(Some(instance_count))
    }

    /// `SceneFrame` を単一の `Instanced Draw Call` でオフスクリーン描画し、RGBA8 ピクセル列を返す。
    pub async fn render_scene_headless(
        &mut self,
        frame: &SceneFrame,
    ) -> Result<RenderedFrame, CompositorError> {
        let width = frame.viewport_width.round() as u32;
        let height = frame.viewport_height.round() as u32;
        if width == 0 || height == 0 {
            return Err(CompositorError::InvalidTargetSize { width, height });
        }

        let instance_count = self.upload_frame_buffers(frame);

        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("penumbra_offscreen_target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let texture_view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let unpadded_bytes_per_row = width * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(align) * align;
        let readback_size = u64::from(padded_bytes_per_row) * u64::from(height);

        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("penumbra_readback_staging"),
            size: readback_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("penumbra_compositor_encoder"),
            });

        self.encode_frame_into_target(instance_count, &texture_view, &mut encoder);

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        self.queue.submit(Some(encoder.finish()));

        let buffer_slice = staging.slice(..);
        let (tx, rx) = oneshot::channel();
        buffer_slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.device.poll(wgpu::Maintain::Wait);

        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(CompositorError::BufferReadback(format!(
                    "map_async error: {e}"
                )));
            }
            Err(e) => {
                return Err(CompositorError::BufferReadback(format!(
                    "readback channel closed: {e}"
                )));
            }
        }

        let mapped = buffer_slice.get_mapped_range();
        let mut rgba_pixels = Vec::with_capacity((unpadded_bytes_per_row * height) as usize);
        for row in 0..height as usize {
            let start = row * (padded_bytes_per_row as usize);
            let end = start + (unpadded_bytes_per_row as usize);
            rgba_pixels.extend_from_slice(&mapped[start..end]);
        }
        drop(mapped);
        staging.unmap();

        Ok(RenderedFrame {
            width,
            height,
            rgba_pixels,
            instance_count,
            secure_chrome_active: frame.diff_summary.secure_chrome_injected,
        })
    }

    /// `McpReadView` からロックフリーで最新 `Snapshot` を読み取り、
    /// 状態変化がある場合（または `force == true`）のみ `Taffy` → `SceneIR` → `wgpu` 描画を実行する。
    pub async fn render_from_read_view<D: StateDomain>(
        &mut self,
        view: &McpReadView<D>,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<RenderedFrame>, CompositorError> {
        let Some((revision, shadow_fp, scene)) =
            self.build_scene_for_view(view, width, height, force)?
        else {
            return Ok(None);
        };

        let rendered = self.render_scene_headless(&scene).await?;
        self.dirty_tracker.record_rendered(
            revision,
            shadow_fp,
            (width, height),
            scene.instance_count(),
        );

        Ok(Some(rendered))
    }

    /// `McpReadView` の最新状態をウィンドウサーフェスへ単一 Instanced Draw Call で描画・表示する。
    pub fn present_from_read_view<D: StateDomain>(
        &mut self,
        surface: &wgpu::Surface<'_>,
        view: &McpReadView<D>,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<usize>, CompositorError> {
        let Some((revision, shadow_fp, scene)) =
            self.build_scene_for_view(view, width, height, force)?
        else {
            return Ok(None);
        };

        let instance_count = self.present_scene(surface, &scene)?;
        self.dirty_tracker
            .record_rendered(revision, shadow_fp, (width, height), instance_count);
        Ok(Some(instance_count))
    }

    /// 与えた `SceneFrame`（起動画面など、ストアの状態に依らないもの）をウィンドウサーフェスへ描画・表示する。
    /// Dirty 追跡には記録しないので、次の `present_from_read_view` は `force` で呼ぶこと。
    pub fn present_scene(
        &mut self,
        surface: &wgpu::Surface<'_>,
        scene: &SceneFrame,
    ) -> Result<usize, CompositorError> {
        let instance_count = self.upload_frame_buffers(scene);
        let output = surface
            .get_current_texture()
            .map_err(|e| CompositorError::SurfaceAcquire(e.to_string()))?;
        let texture_view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("penumbra_surface_encoder"),
            });
        self.encode_frame_into_target(instance_count, &texture_view, &mut encoder);

        self.queue.submit(Some(encoder.finish()));
        output.present();
        Ok(instance_count)
    }
}

async fn request_adapter_with_fallback(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, CompositorError> {
    if let Some(a) = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface,
            force_fallback_adapter: false,
        })
        .await
    {
        return Ok(a);
    }

    instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface,
            force_fallback_adapter: true,
        })
        .await
        .ok_or(CompositorError::NoAdapterAvailable)
}

fn encode_viewport_uniform(width: f32, height: f32) -> [u8; 16] {
    let mut out = [0_u8; 16];
    out[0..4].copy_from_slice(&width.to_ne_bytes());
    out[4..8].copy_from_slice(&height.to_ne_bytes());
    out
}

// `QuadInstance` 構造体サイズが WGSL 48 バイト契約と一致することをコンパイル時検証
const _: () = assert!(size_of::<QuadInstance>() == QUAD_INSTANCE_BYTE_SIZE);
