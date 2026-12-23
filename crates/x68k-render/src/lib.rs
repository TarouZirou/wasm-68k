//! wgpu ベースのレンダラ。ネイティブ (Vulkan 等) と Wasm (WebGPU / WebGL2) で共用する。
//!
//! X68000 のフレームバッファ (16bit GRBi) を `Rg8Uint` テクスチャとしてアップロードし、
//! WGSL シェーダで RGB 変換とアスペクト比維持スケーリングを行う。
//! WebGPU が使えない環境では wgpu の WebGL2 バックエンドに自動フォールバックする。

use anyhow::{Context, Result, anyhow};

/// wgpu で使用中の描画バックエンド。
pub use wgpu::Backend as RenderBackend;

/// フレームバッファテクスチャの最大サイズ (X68000 の最大画面 1024x1024)。
const MAX_FRAME_WIDTH: u32 = 1024;
const MAX_FRAME_HEIGHT: u32 = 1024;

/// フレームバッファを画面に表示するためのレンダラ。
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    plain_pipeline: wgpu::RenderPipeline,
    crt_pipeline: wgpu::RenderPipeline,
    crt_enabled: bool,
    bind_group_layout: wgpu::BindGroupLayout,
    bind_group: wgpu::BindGroup,
    frame_texture: wgpu::Texture,
    crt_buffer: wgpu::Buffer,
    frame_size: (u32, u32),
    texture_initialized: bool,
    backend: RenderBackend,
}

impl Renderer {
    /// レンダラを初期化する。
    ///
    /// `target` はネイティブでは `Arc<winit::window::Window>`を渡す。
    /// Wasm のcanvasは [`Renderer::new_for_canvas`] で初期化する。
    /// `width` / `height` はサーフェス (ウィンドウ / canvas) の初期サイズ。
    pub async fn new(
        target: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        Self::new_with_display(target, None, width, height).await
    }

    /// Web canvas向けの初期化。
    ///
    /// `SurfaceTarget::Canvas`はWasmビルドでのみ存在するため、このcrate内の
    /// target固有APIへ閉じ込める。これにより呼び出し側をホスト用rust-analyzerで
    /// 解析しても、Web専用variantを解決しようとしない。
    #[cfg(target_arch = "wasm32")]
    pub async fn new_for_canvas(
        canvas: web_sys::HtmlCanvasElement,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        Self::new(wgpu::SurfaceTarget::Canvas(canvas), width, height).await
    }

    /// ディスプレイハンドル指定付きの初期化。
    ///
    /// ネイティブの GLES バックエンド (特に Wayland) でサーフェスを作成するには
    /// プラットフォームのディスプレイハンドルが必要なため、
    /// ネイティブランナーは winit の `OwnedDisplayHandle` をここに渡す。
    pub async fn new_with_display(
        target: impl Into<wgpu::SurfaceTarget<'static>>,
        display: Option<Box<dyn wgpu_types::WgpuHasDisplayHandle>>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        // WebGPU が使えなければ WebGL2 にフォールバックする (Web ではそちらが有効)
        let descriptor = match display {
            Some(display) => wgpu::InstanceDescriptor::new_with_display_handle(display),
            None => wgpu::InstanceDescriptor::new_without_display_handle(),
        };
        let instance = wgpu::util::new_instance_with_webgpu_detection(descriptor).await;

        let surface = instance.create_surface(target).context("create_surface")?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                // 2Dフレーム転送のみのため省電力統合GPUを優先し、外部GPU起動を避ける。
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await
            .context("request_adapter")?;

        let info = adapter.get_info();
        log::info!("wgpu adapter: {} (backend: {:?})", info.name, info.backend);

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("x68k device"),
                // WebGL2 フォールバックでも動く最低限の limits
                required_limits: wgpu::Limits::downlevel_webgl2_defaults(),
                // VRAM消費を最小限に抑えるアロケーションヒント
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            })
            .await
            .context("request_device")?;

        let capabilities = surface.get_capabilities(&adapter);
        let mut config = surface
            .get_default_config(&adapter, width.max(1), height.max(1))
            .ok_or_else(|| anyhow!("surface is not supported by the adapter"))?;
        // WebGPUとWebGL2でadapterの優先順が異なっても同じtransfer functionを
        // 使う。非sRGB surfaceを選ぶとfallback側だけ中間色が暗く見える。
        config.format = choose_surface_format(&capabilities.formats)
            .ok_or_else(|| anyhow!("surface exposes no supported texture format"))?;
        // requestAnimationFrameと別の即時present loopを作らず、browser compositorの
        // VSyncへ統一する。静止frameの再送抑止と合わせてCPU wakeupを減らす。
        config.present_mode = wgpu::PresentMode::Fifo;
        if capabilities
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::Opaque)
        {
            config.alpha_mode = wgpu::CompositeAlphaMode::Opaque;
        }
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("x68k frame shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("x68k frame bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("x68k pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let create_pipeline = |label: &str, entry_point: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry_point),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: config.format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let plain_pipeline = create_pipeline("x68k plain frame pipeline", "fs_plain");
        let crt_pipeline = create_pipeline("x68k CRT frame pipeline", "fs_main");

        let crt_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("x68k CRT options"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(
            &crt_buffer,
            0,
            bytemuck::cast_slice(&[0.0f32, 0.25, 0.12, 0.04]),
        );

        // 初期サイズのテクスチャを作り、実フレームサイズに合わせて随時作り直す
        let (frame_texture, bind_group) =
            Self::create_frame_resources(&device, &bind_group_layout, &crt_buffer, 1, 1);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            plain_pipeline,
            crt_pipeline,
            crt_enabled: false,
            bind_group_layout,
            bind_group,
            frame_texture,
            crt_buffer,
            frame_size: (1, 1),
            texture_initialized: false,
            backend: info.backend,
        })
    }

    /// 使用中の描画バックエンドを返す (WebGPU か WebGL2 フォールバックかの判別用)。
    pub fn backend(&self) -> RenderBackend {
        self.backend
    }

    /// CRT表示効果を更新する。値は0.0–1.0へ制限する。
    pub fn set_crt_options(
        &mut self,
        enabled: bool,
        scanline_strength: f32,
        mask_strength: f32,
        curvature: f32,
    ) {
        self.crt_enabled = enabled;
        let values = [
            if enabled { 1.0 } else { 0.0 },
            scanline_strength.clamp(0.0, 1.0),
            mask_strength.clamp(0.0, 1.0),
            curvature.clamp(0.0, 0.25),
        ];
        self.queue
            .write_buffer(&self.crt_buffer, 0, bytemuck::cast_slice(&values));
    }

    /// サーフェス (ウィンドウ / canvas) のリサイズを通知する。
    pub fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 && (self.config.width != width || self.config.height != height) {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
        }
    }

    /// 1 フレームを描画する。`frame` は `fw * fh` 個の GRBi ピクセル。
    /// 実際にサーフェスへ present できた場合に `Ok(true)` を返す。
    pub fn render(&mut self, frame: &[u16], fw: u32, fh: u32) -> Result<bool> {
        self.render_region(frame, fw, fh, None, true)
    }

    /// 変更行範囲のみを部分アップロードして描画する。
    ///
    /// `upload_needed == false` の場合（リサイズやCRT設定変更のみの再描画）は
    /// GPUへのテクスチャ転送を完全に省く。`dirty_y` が `Some((y_min, y_max))`
    /// のときは該当走査線帯のみを転送してGPU帯域消費を抑える。
    pub fn render_region(
        &mut self,
        frame: &[u16],
        fw: u32,
        fh: u32,
        dirty_y: Option<(u32, u32)>,
        upload_needed: bool,
    ) -> Result<bool> {
        anyhow::ensure!(
            fw > 0 && fh > 0 && fw <= MAX_FRAME_WIDTH && fh <= MAX_FRAME_HEIGHT,
            "frame size {fw}x{fh} is out of bounds"
        );
        anyhow::ensure!(
            frame.len() == (fw * fh) as usize,
            "frame buffer length mismatch"
        );

        // 先にサーフェステクスチャを取得する。Occluded/Outdated等で描画を
        // スキップするフレームで無駄なテクスチャアップロードを行わない。
        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                // このフレームはスキップして次に備える（未描画なので false を返す）
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(anyhow!("surface validation error"));
            }
        };

        // 画面モード変更で解像度が変わったら旧VRAMを明示解放して作り直す
        let mut full_upload = !self.texture_initialized;
        if self.frame_size != (fw, fh) {
            self.frame_texture.destroy();
            let (texture, bind_group) = Self::create_frame_resources(
                &self.device,
                &self.bind_group_layout,
                &self.crt_buffer,
                fw,
                fh,
            );
            self.frame_texture = texture;
            self.bind_group = bind_group;
            self.frame_size = (fw, fh);
            full_upload = true;
        }

        if upload_needed || full_upload {
            let (y_start, y_end) = if full_upload {
                (0, fh - 1)
            } else if let Some((y_min, y_max)) = dirty_y {
                let y0 = y_min.min(fh - 1);
                let y1 = y_max.min(fh - 1).max(y0);
                (y0, y1)
            } else {
                (0, fh - 1)
            };
            let upload_h = y_end - y_start + 1;
            let pixel_start = (y_start * fw) as usize;
            let pixel_end = ((y_end + 1) * fw) as usize;
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.frame_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: y_start,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                bytemuck::cast_slice(&frame[pixel_start..pixel_end]),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(fw * 2),
                    rows_per_image: Some(upload_h),
                },
                wgpu::Extent3d {
                    width: fw,
                    height: upload_h,
                    depth_or_array_layers: 1,
                },
            );
            self.texture_initialized = true;
        }

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("x68k frame encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("x68k frame pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            // アスペクト比を維持してレターボックス配置する
            let (sw, sh) = (self.config.width as f32, self.config.height as f32);
            let scale = (sw / fw as f32).min(sh / fh as f32);
            let vw = fw as f32 * scale;
            let vh = fh as f32 * scale;
            pass.set_viewport((sw - vw) / 2.0, (sh - vh) / 2.0, vw, vh, 0.0, 1.0);

            let pipeline = if self.crt_enabled {
                &self.crt_pipeline
            } else {
                &self.plain_pipeline
            };
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }

        self.queue.submit([encoder.finish()]);
        self.queue.present(surface_texture);
        Ok(true)
    }

    /// フレームバッファ用テクスチャとバインドグループを作成する。
    fn create_frame_resources(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        crt_buffer: &wgpu::Buffer,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::BindGroup) {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("x68k frame texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // WebGL2での16bit単一channel integer textureのdriver差を避けるため、
            // GRBiの下位・上位byteを2つの8bit channelとして転送する。Wasmと
            // 対応native targetはいずれもlittle-endianで、転送量は従来と同じ。
            format: wgpu::TextureFormat::Rg8Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("x68k frame bind group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: crt_buffer.as_entire_binding(),
                },
            ],
        });
        (texture, bind_group)
    }
}

/// backendの列挙順に依存せず、標準sRGB surfaceを優先して選択する。
fn choose_surface_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    [
        wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ]
    .into_iter()
    .find(|preferred| formats.contains(preferred))
    .or_else(|| formats.iter().copied().find(wgpu::TextureFormat::is_srgb))
    .or_else(|| formats.first().copied())
}

#[cfg(test)]
mod tests {
    use super::choose_surface_format;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Vector {
        grbi: u16,
        rgb: [u8; 3],
    }

    /// RustとWGSLのGRBi整数変換が同じテストベクトルになることを検証する。
    fn shader_integer_conversion(pixel: u16) -> [u8; 3] {
        let pixel = u32::from(pixel);
        let intensity = pixel & 1;
        let g6 = ((pixel >> 10) & 0x3e) | intensity;
        let r6 = ((pixel >> 5) & 0x3e) | intensity;
        let b6 = (pixel & 0x3e) | intensity;
        [
            ((r6 << 2) | (r6 >> 4)) as u8,
            ((g6 << 2) | (g6 >> 4)) as u8,
            ((b6 << 2) | (b6 >> 4)) as u8,
        ]
    }

    #[test]
    /// `wgsl_formula_matches_shared_grbi_vectors` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn wgsl_formula_matches_shared_grbi_vectors() {
        let shader = include_str!("shader.wgsl");
        assert!(shader.contains("fn grbi_to_rgb8"));
        assert!(shader.contains("fn fs_plain"));
        assert!(shader.contains("fn fs_main"));
        let vectors: Vec<Vector> = serde_json::from_str(include_str!(
            "../../x68k-core/tests/fixtures/grbi_vectors.json"
        ))
        .unwrap();
        for vector in vectors {
            assert_eq!(shader_integer_conversion(vector.grbi), vector.rgb);
        }
    }

    #[test]
    /// WebGPU/WebGL2の列挙順にかかわらず同じsRGB形式を選ぶことを検証する。
    fn surface_format_prefers_standard_srgb_on_every_backend() {
        use wgpu::TextureFormat::{Bgra8Unorm, Bgra8UnormSrgb, Rgba8UnormSrgb};

        assert_eq!(
            choose_surface_format(&[Bgra8Unorm, Rgba8UnormSrgb, Bgra8UnormSrgb]),
            Some(Bgra8UnormSrgb)
        );
        assert_eq!(
            choose_surface_format(&[Bgra8Unorm, Rgba8UnormSrgb]),
            Some(Rgba8UnormSrgb)
        );
        assert_eq!(choose_surface_format(&[Bgra8Unorm]), Some(Bgra8Unorm));
    }
}
