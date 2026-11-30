use crate::core_types::{Revision, StateDomain};
use crate::layout_engine::{HitTestResult, LayoutError, RetainedLayoutEngine};
use crate::runtime_model::{BranchStatus, Snapshot};
use crate::scene_ir::{
    QUAD_INSTANCE_BYTE_SIZE, QuadInstance, SceneError, SceneFrame, SceneIrBuilder,
};
use crate::workers::McpReadView;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::oneshot;

/// `GpuCompositor` が返すエラー型。
#[derive(Debug, Error)]
pub enum CompositorError {
    #[error("no compatible wgpu adapter available (neither hardware nor fallback)")]
    NoAdapterAvailable,
    #[error("failed to request wgpu device: {0}")]
    DeviceRequest(String),
    #[error("invalid render target size ({width}x{height})")]
    InvalidTargetSize { width: u32, height: u32 },
    #[error("failed to read back rendered frame buffer: {0}")]
    BufferReadback(String),
    #[error("layout error: {0}")]
    Layout(#[from] LayoutError),
    #[error("scene IR error: {0}")]
    Scene(#[from] SceneError),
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
        let adapter = match instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
            })
            .await
        {
            Some(a) => a,
            None => instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: true,
                })
                .await
                .ok_or(CompositorError::NoAdapterAvailable)?,
        };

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
                    format: wgpu::TextureFormat::Rgba8Unorm,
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

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("penumbra_3layer_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &texture_view,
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
        if width == 0 || height == 0 {
            return Err(CompositorError::InvalidTargetSize { width, height });
        }

        let snap = view.snapshot();
        let shadow_fp = DirtyFrameTracker::compute_shadow_fingerprint(&snap);
        let viewport = (width, height);

        if !force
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
        let scene = self.scene_builder.build_frame(
            self.layout_engine.computed_nodes(),
            width_f32,
            height_f32,
            snap.has_pending_approval(),
            diff_count,
        )?;

        let rendered = self.render_scene_headless(&scene).await?;
        self.dirty_tracker.record_rendered(
            snap.revision,
            shadow_fp,
            viewport,
            scene.instance_count(),
        );

        Ok(Some(rendered))
    }
}

fn encode_viewport_uniform(width: f32, height: f32) -> [u8; 16] {
    let mut out = [0_u8; 16];
    out[0..4].copy_from_slice(&width.to_ne_bytes());
    out[4..8].copy_from_slice(&height.to_ne_bytes());
    out
}

// `QuadInstance` 構造体サイズが WGSL 48 バイト契約と一致することをコンパイル時検証
const _: () = assert!(size_of::<QuadInstance>() == QUAD_INSTANCE_BYTE_SIZE);
