use crate::decoder::DecodedFrame;
use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

const VIDEO_SHADER_WGSL: &str = r#"
struct Uniforms {
    // 0 = YUV 4:4:4 Full-Range BT.709, 1 = RGBA8 direct, 2 = BGRA8 native (zero CPU swizzle)
    mode: u32,
    // 1 if render target is an sRGB format (convert sRGB -> linear before output)
    output_is_srgb: u32,
    source_step: vec2<f32>,
    // Normalized source UV sub-rectangle: (src_x, src_y, src_w, src_h).
    // (0, 0, 1, 1) for Fit mode; cropped exact physical-pixel sub-rect for 1:1 mode.
    uv_rect: vec4<f32>,
};

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var tex_rgba: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;
@group(0) @binding(5) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    // Fullscreen triangle covering clip space [-1, 1]
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 2.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(2.0, 0.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = u.uv_rect.xy + uvs[idx] * u.uv_rect.zw;
    return out;
}

fn srgb_channel_to_linear(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_channel_to_linear(rgb.r),
        srgb_channel_to_linear(rgb.g),
        srgb_channel_to_linear(rgb.b),
    );
}

// The sampling footprint is in source pixels per display pixel. For upscaling
// bias linear interpolation toward pixel centers, with no overshoot. At
// reduced sizes integrate the footprint instead of losing thin strokes.
fn desktop_sample(tex: texture_2d<f32>, uv: vec2<f32>) -> vec3<f32> {
    let size = vec2<f32>(textureDimensions(tex));
    let step_px = u.source_step;
    if (max(step_px.x, step_px.y) > 1.05) {
        let d = min(max(step_px - 1.0, vec2<f32>(0.0)) * 0.5, step_px * 0.25) / size;
        let cross = vec2<f32>(d.x, -d.y);
        return 0.25 * (
            textureSampleLevel(tex, samp, uv + d, 0.0).rgb +
            textureSampleLevel(tex, samp, uv - d, 0.0).rgb +
            textureSampleLevel(tex, samp, uv + cross, 0.0).rgb +
            textureSampleLevel(tex, samp, uv - cross, 0.0).rgb
        );
    }
    if (max(step_px.x, step_px.y) < 0.99) {
        let pixel = uv * size - 0.5;
        let f = fract(pixel);
        let eased = f * f * (3.0 - 2.0 * f);
        let weight = clamp((1.0 - step_px) * 2.0, vec2<f32>(0.0), vec2<f32>(1.0));
        let center = floor(pixel) + 0.5 + mix(f, eased, weight);
        return textureSampleLevel(tex, samp, center / size, 0.0).rgb;
    }
    return textureSampleLevel(tex, samp, uv, 0.0).rgb;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var rgb: vec3<f32>;
    if (u.mode == 0u) {
        // Exact ITU-R BT.709 Full-Range YUV 4:4:4 -> sRGB
        let y = desktop_sample(tex_y, in.uv).r;
        // R8Unorm maps the 8-bit neutral chroma code 128 to 128/255.
        let neutral = 128.0 / 255.0;
        let cb = desktop_sample(tex_u, in.uv).r - neutral;
        let cr = desktop_sample(tex_v, in.uv).r - neutral;
        let r = clamp(y + 1.5748 * cr, 0.0, 1.0);
        let g = clamp(y - 0.187324 * cb - 0.468124 * cr, 0.0, 1.0);
        let b = clamp(y + 1.8556 * cb, 0.0, 1.0);
        rgb = vec3<f32>(r, g, b);
    } else if (u.mode == 1u) {
        rgb = desktop_sample(tex_rgba, in.uv);
    } else {
        // BGRA8 raw bytes uploaded to Rgba8Unorm -> swap .bgr on GPU at zero CPU cost!
        rgb = desktop_sample(tex_rgba, in.uv).bgr;
    }

    if (u.output_is_srgb == 1u) {
        rgb = srgb_to_linear(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct VideoUniforms {
    mode: u32,
    output_is_srgb: u32,
    source_step: [f32; 2],
    uv_rect: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ViewScaleMode {
    #[default]
    Fit,
    Fill,
    Pixel1To1,
    /// Magnification relative to the fitted image.
    Zoom(f32),
}

impl ViewScaleMode {
    pub fn toggle_pixels(self) -> Self {
        if self == Self::Pixel1To1 {
            Self::Fit
        } else {
            Self::Pixel1To1
        }
    }
}

/// Position is normalized to the source image, so resizing a window or moving
/// it between Retina and standard displays keeps the same point in view.
#[derive(Debug, Clone, Copy)]
pub struct VideoView {
    pub mode: ViewScaleMode,
    center: [f32; 2],
}

impl VideoView {
    pub fn new(mode: ViewScaleMode) -> Self {
        Self {
            mode,
            center: [0.5, 0.5],
        }
    }

    pub fn viewport(self, window: [u32; 2], video: [u32; 2]) -> VideoViewport {
        if window.contains(&0) || video.contains(&0) {
            return VideoViewport::default();
        }
        let [ww, wh] = window.map(|n| n as f32);
        let [vw, vh] = video.map(|n| n as f32);
        let fit = (ww / vw).min(wh / vh);
        let scale = match self.mode {
            ViewScaleMode::Fit => fit,
            ViewScaleMode::Fill => (ww / vw).max(wh / vh),
            ViewScaleMode::Pixel1To1 => 1.0,
            ViewScaleMode::Zoom(factor) => fit * factor,
        };
        let axis = |win: f32, src: f32, focus: f32| {
            let size = (src * scale).round().clamp(1.0, win);
            let offset = ((win - size) * 0.5).floor();
            let visible = if (src * scale).round() <= win {
                src
            } else {
                win / scale
            };
            let mut start = (focus * src - visible * 0.5).clamp(0.0, (src - visible).max(0.0));
            if self.mode == ViewScaleMode::Pixel1To1 {
                start = start.floor();
            }
            (offset, size, start / src, visible / src)
        };
        let (x, width, src_x, src_w) = axis(ww, vw, self.center[0]);
        let (y, height, src_y, src_h) = axis(wh, vh, self.center[1]);
        VideoViewport {
            x,
            y,
            width,
            height,
            src_x,
            src_y,
            src_w,
            src_h,
        }
    }

    pub fn zoom_at(
        &mut self,
        window: [u32; 2],
        video: [u32; 2],
        factor: f32,
        pointer: Option<[f32; 2]>,
    ) {
        let previous = self.viewport(window, video);
        if previous.width == 0.0 || !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let [ww, wh] = window.map(|n| n as f32);
        let [vw, vh] = video.map(|n| n as f32);
        let fit = (ww / vw).min(wh / vh);
        let relative = match self.mode {
            ViewScaleMode::Fit => 1.0,
            ViewScaleMode::Fill => (ww / vw).max(wh / vh) / fit,
            ViewScaleMode::Pixel1To1 => 1.0 / fit,
            ViewScaleMode::Zoom(value) => value,
        };
        // On Retina a native pixel view can be smaller than the fitted view.
        // Keep pinch direction consistent and stop at Fit when crossing it.
        let native = 1.0 / fit;
        let zoom = (relative * factor).clamp(native.min(1.0), native.max(8.0));
        if zoom == 1.0 || (relative - 1.0) * (zoom - 1.0) < 0.0 {
            *self = Self::new(ViewScaleMode::Fit);
            return;
        }
        if native < 1.0 && zoom == native {
            *self = Self::new(ViewScaleMode::Pixel1To1);
            return;
        }
        let [x, y] = pointer
            .filter(|[x, y]| previous.map_pointer(*x, *y).is_some())
            .unwrap_or([ww * 0.5, wh * 0.5]);
        let Some((u, v)) = previous.map_pointer(x, y) else { return };
        self.mode = ViewScaleMode::Zoom(zoom);
        let next = self.viewport(window, video);
        // Keep the source pixel under the cursor fixed on both axes where possible.
        self.center = [
            (u + (ww * 0.5 - x) / (vw * fit * zoom))
                .clamp(next.src_w * 0.5, 1.0 - next.src_w * 0.5),
            (v + (wh * 0.5 - y) / (vh * fit * zoom))
                .clamp(next.src_h * 0.5, 1.0 - next.src_h * 0.5),
        ];
    }

    pub fn pan_at_edge(&mut self, vp: VideoViewport, pointer: [f32; 2], elapsed: f32) -> bool {
        if vp.map_pointer(pointer[0], pointer[1]).is_none() {
            return false;
        }
        let pan = |center: &mut f32, pos: f32, size: f32, visible: f32| {
            let edge = (size * 0.08).min(64.0);
            let speed = (1.0 - pos / edge).max(0.0) - (1.0 - (size - pos) / edge).max(0.0);
            let min = visible * 0.5;
            let prev = center.clamp(min, 1.0 - min);
            *center = (prev - speed * visible * elapsed.min(0.05)).clamp(min, 1.0 - min);
            *center != prev
        };
        let moved_x = pan(&mut self.center[0], pointer[0] - vp.x, vp.width, vp.src_w);
        let moved_y = pan(&mut self.center[1], pointer[1] - vp.y, vp.height, vp.src_h);
        moved_x || moved_y
    }
}

/// Physical pixel rectangle where the remote desktop video is rendered inside the client window,
/// together with the normalized source UV sub-rectangle being displayed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoViewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub src_x: f32,
    pub src_y: f32,
    pub src_w: f32,
    pub src_h: f32,
}

impl Default for VideoViewport {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            src_x: 0.0,
            src_y: 0.0,
            src_w: 1.0,
            src_h: 1.0,
        }
    }
}

impl VideoViewport {
    fn is_native_pixel_scale(&self, width: u32, height: u32) -> bool {
        (self.src_w * width as f32 - self.width).abs() < 0.001
            && (self.src_h * height as f32 - self.height).abs() < 0.001
    }

    /// Map a physical window pointer coordinate `(px, py)` to normalized remote desktop `[0.0, 1.0]`.
    pub fn map_pointer(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        if px < self.x || px >= self.x + self.width || py < self.y || py >= self.y + self.height {
            return None;
        }
        let lx = ((px - self.x) / self.width).clamp(0.0, 1.0);
        let ly = ((py - self.y) / self.height).clamp(0.0, 1.0);
        let nx = (self.src_x + lx * self.src_w).clamp(0.0, 1.0);
        let ny = (self.src_y + ly * self.src_h).clamp(0.0, 1.0);
        Some((nx, ny))
    }
}

pub struct VideoRenderer {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler_linear: wgpu::Sampler,
    sampler_nearest: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    output_is_srgb: bool,

    tex_y: wgpu::Texture,
    tex_u: wgpu::Texture,
    tex_v: wgpu::Texture,
    tex_rgba: wgpu::Texture,
    bind_group_linear: wgpu::BindGroup,
    bind_group_nearest: wgpu::BindGroup,

    pub video_width: u32,
    pub video_height: u32,
    pub has_frame: bool,
    current_mode: u32,
    #[cfg(target_os = "macos")]
    tex_rgba_is_external: bool,
    #[cfg(target_os = "macos")]
    active_metal_pb: Option<std::sync::Arc<crate::videotoolbox::RetainedPixelBuffer>>,
}

impl VideoRenderer {
    pub fn new(device: &wgpu::Device, surface_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("prism_video_shader"),
            source: wgpu::ShaderSource::Wgsl(VIDEO_SHADER_WGSL.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("prism_video_bgl"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                tex_entry(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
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
            label: Some("prism_video_pl"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("prism_video_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let sampler_linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("prism_linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let sampler_nearest = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("prism_nearest"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let output_is_srgb = surface_format.is_srgb();
        let init_uniforms = VideoUniforms {
            mode: 1,
            output_is_srgb: u32::from(output_is_srgb),
            source_step: [1.0; 2],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
        };
        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("prism_video_uniforms"),
            contents: bytemuck::bytes_of(&init_uniforms),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let (tex_y, tex_u, tex_v, tex_rgba) = Self::create_textures(device, 2, 2);
        let (bind_group_linear, bind_group_nearest) = Self::create_bind_groups(
            device,
            &bind_group_layout,
            &tex_y,
            &tex_u,
            &tex_v,
            &tex_rgba,
            &sampler_linear,
            &sampler_nearest,
            &uniform_buf,
        );

        Self {
            pipeline,
            bind_group_layout,
            sampler_linear,
            sampler_nearest,
            uniform_buf,
            output_is_srgb,
            tex_y,
            tex_u,
            tex_v,
            tex_rgba,
            bind_group_linear,
            bind_group_nearest,
            video_width: 0,
            video_height: 0,
            has_frame: false,
            current_mode: 1,
            #[cfg(target_os = "macos")]
            tex_rgba_is_external: false,
            #[cfg(target_os = "macos")]
            active_metal_pb: None,
        }
    }

    fn create_textures(
        device: &wgpu::Device,
        w: u32,
        h: u32,
    ) -> (wgpu::Texture, wgpu::Texture, wgpu::Texture, wgpu::Texture) {
        let make = |label: &str, format: wgpu::TextureFormat| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w.max(1),
                    height: h.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        (
            make("tex_y", wgpu::TextureFormat::R8Unorm),
            make("tex_u", wgpu::TextureFormat::R8Unorm),
            make("tex_v", wgpu::TextureFormat::R8Unorm),
            make("tex_rgba", wgpu::TextureFormat::Rgba8Unorm),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_bind_groups(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        tex_y: &wgpu::Texture,
        tex_u: &wgpu::Texture,
        tex_v: &wgpu::Texture,
        tex_rgba: &wgpu::Texture,
        sampler_linear: &wgpu::Sampler,
        sampler_nearest: &wgpu::Sampler,
        uniform_buf: &wgpu::Buffer,
    ) -> (wgpu::BindGroup, wgpu::BindGroup) {
        let vy = tex_y.create_view(&Default::default());
        let vu = tex_u.create_view(&Default::default());
        let vv = tex_v.create_view(&Default::default());
        let vrgba = tex_rgba.create_view(&Default::default());

        let make_bg = |label: &str, sampler: &wgpu::Sampler| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&vy),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&vu),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&vv),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&vrgba),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: uniform_buf.as_entire_binding(),
                    },
                ],
            })
        };

        (
            make_bg("bg_linear", sampler_linear),
            make_bg("bg_nearest", sampler_nearest),
        )
    }

    fn ensure_size(&mut self, device: &wgpu::Device, w: u32, h: u32) -> bool {
        #[cfg(target_os = "macos")]
        let was_external = self.tex_rgba_is_external;
        #[cfg(not(target_os = "macos"))]
        let was_external = false;

        if self.video_width == w && self.video_height == h && !was_external {
            return false;
        }
        let (ty, tu, tv, trgba) = Self::create_textures(device, w, h);
        let (bgl, bgn) = Self::create_bind_groups(
            device,
            &self.bind_group_layout,
            &ty,
            &tu,
            &tv,
            &trgba,
            &self.sampler_linear,
            &self.sampler_nearest,
            &self.uniform_buf,
        );
        self.tex_y = ty;
        self.tex_u = tu;
        self.tex_v = tv;
        self.tex_rgba = trgba;
        self.bind_group_linear = bgl;
        self.bind_group_nearest = bgn;
        self.video_width = w;
        self.video_height = h;
        #[cfg(target_os = "macos")]
        {
            self.tex_rgba_is_external = false;
            self.active_metal_pb = None;
        }
        true
    }

    pub fn upload_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, frame: &DecodedFrame) {
        match frame {
            DecodedFrame::Yuv444 {
                width,
                height,
                y,
                u,
                v,
            } => {
                self.ensure_size(device, *width, *height);
                upload_r8(queue, &self.tex_y, *width, *height, y);
                upload_r8(queue, &self.tex_u, *width, *height, u);
                upload_r8(queue, &self.tex_v, *width, *height, v);
                self.current_mode = 0;
                self.has_frame = true;
            }
            DecodedFrame::Rgba8 {
                width,
                height,
                rgba,
                dirty_rects,
            } => {
                let resized = self.ensure_size(device, *width, *height);
                if resized || dirty_rects.is_none() {
                    queue.write_texture(
                        wgpu::ImageCopyTexture {
                            texture: &self.tex_rgba,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        rgba,
                        wgpu::ImageDataLayout {
                            offset: 0,
                            bytes_per_row: Some(*width * 4),
                            rows_per_image: Some(*height),
                        },
                        wgpu::Extent3d {
                            width: *width,
                            height: *height,
                            depth_or_array_layers: 1,
                        },
                    );
                } else if let Some(rects) = dirty_rects {
                    let stride = (*width as u64) * 4;
                    for r in rects {
                        let x = r.x.min(*width);
                        let y = r.y.min(*height);
                        let rw = r.width.min(width.saturating_sub(x));
                        let rh = r.height.min(height.saturating_sub(y));
                        if rw == 0 || rh == 0 {
                            continue;
                        }
                        let byte_off = (y as u64) * stride + (x as u64) * 4;
                        queue.write_texture(
                            wgpu::ImageCopyTexture {
                                texture: &self.tex_rgba,
                                mip_level: 0,
                                origin: wgpu::Origin3d { x, y, z: 0 },
                                aspect: wgpu::TextureAspect::All,
                            },
                            rgba,
                            wgpu::ImageDataLayout {
                                offset: byte_off,
                                bytes_per_row: Some(*width * 4),
                                rows_per_image: Some(*height),
                            },
                            wgpu::Extent3d {
                                width: rw,
                                height: rh,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                }
                self.current_mode = 1;
                self.has_frame = true;
            }
            DecodedFrame::Bgra8 {
                width,
                height,
                bgra,
            } => {
                self.ensure_size(device, *width, *height);
                queue.write_texture(
                    wgpu::ImageCopyTexture {
                        texture: &self.tex_rgba,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    bgra,
                    wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(*width * 4),
                        rows_per_image: Some(*height),
                    },
                    wgpu::Extent3d {
                        width: *width,
                        height: *height,
                        depth_or_array_layers: 1,
                    },
                );
                self.current_mode = 2;
                self.has_frame = true;
            }
            #[cfg(target_os = "macos")]
            DecodedFrame::MetalSurface(pb) => {
                if let Some(imported) = import_metal_cvpixelbuffer(device, pb) {
                    let (bgl, bgn) = Self::create_bind_groups(
                        device,
                        &self.bind_group_layout,
                        &self.tex_y,
                        &self.tex_u,
                        &self.tex_v,
                        &imported,
                        &self.sampler_linear,
                        &self.sampler_nearest,
                        &self.uniform_buf,
                    );
                    self.tex_rgba = imported;
                    self.bind_group_linear = bgl;
                    self.bind_group_nearest = bgn;
                    self.video_width = pb.width;
                    self.video_height = pb.height;
                    self.tex_rgba_is_external = true;
                    self.active_metal_pb = Some(pb.clone());
                    // MTLPixelFormatBGRA8Unorm swizzles BGRA->RGBA in Metal hardware (mode = 1)
                    self.current_mode = 1;
                    self.has_frame = true;
                } else {
                    // Graceful CPU fallback if HAL device is not Metal
                    let bgra = pb.copy_bgra();
                    if !bgra.is_empty() {
                        self.ensure_size(device, pb.width, pb.height);
                        queue.write_texture(
                            wgpu::ImageCopyTexture {
                                texture: &self.tex_rgba,
                                mip_level: 0,
                                origin: wgpu::Origin3d::ZERO,
                                aspect: wgpu::TextureAspect::All,
                            },
                            &bgra,
                            wgpu::ImageDataLayout {
                                offset: 0,
                                bytes_per_row: Some(pb.width * 4),
                                rows_per_image: Some(pb.height),
                            },
                            wgpu::Extent3d {
                                width: pb.width,
                                height: pb.height,
                                depth_or_array_layers: 1,
                            },
                        );
                        self.current_mode = 2;
                        self.has_frame = true;
                    }
                }
            }
        }
    }

    pub fn render(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        vp: VideoViewport,
    ) {
        let uni = VideoUniforms {
            mode: self.current_mode,
            output_is_srgb: u32::from(self.output_is_srgb),
            source_step: [
                vp.src_w * self.video_width as f32 / vp.width.max(1.0),
                vp.src_h * self.video_height as f32 / vp.height.max(1.0),
            ],
            uv_rect: [vp.src_x, vp.src_y, vp.src_w, vp.src_h],
        };
        queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uni));

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("prism_video_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.04,
                        g: 0.045,
                        b: 0.06,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });

        if self.has_frame && vp.width > 0.0 && vp.height > 0.0 {
            pass.set_viewport(vp.x, vp.y, vp.width, vp.height, 0.0, 1.0);
            pass.set_pipeline(&self.pipeline);
            let use_nearest = vp.is_native_pixel_scale(self.video_width, self.video_height);
            let bg = if use_nearest {
                &self.bind_group_nearest
            } else {
                &self.bind_group_linear
            };
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

fn tex_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn upload_r8(queue: &wgpu::Queue, tex: &wgpu::Texture, w: u32, h: u32, data: &[u8]) {
    queue.write_texture(
        wgpu::ImageCopyTexture {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::ImageDataLayout {
            offset: 0,
            bytes_per_row: Some(w),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(target_os = "macos")]
fn import_metal_cvpixelbuffer(
    device: &wgpu::Device,
    pb: &crate::videotoolbox::RetainedPixelBuffer,
) -> Option<wgpu::Texture> {
    use metal::foreign_types::ForeignType;
    use std::ffi::c_void;

    extern "C" {
        fn prism_metal_texture_from_cvpixelbuffer(
            mtl_device_ptr: *mut c_void,
            cv_pixel_buffer_ptr: *mut c_void,
            width: u32,
            height: u32,
        ) -> *mut c_void;
    }

    let raw_hal_tex = unsafe {
        device.as_hal::<wgpu::hal::api::Metal, _, Option<wgpu::hal::metal::Texture>>(|hal_dev| {
            let hal_dev = hal_dev?;
            let raw_dev_guard = hal_dev.raw_device().lock();
            let raw_dev_ptr = raw_dev_guard.as_ptr() as *mut c_void;
            let raw_tex_ptr = prism_metal_texture_from_cvpixelbuffer(
                raw_dev_ptr,
                pb.as_ptr(),
                pb.width,
                pb.height,
            );
            drop(raw_dev_guard);
            if raw_tex_ptr.is_null() {
                return None;
            }
            let mtl_tex = metal::Texture::from_ptr(raw_tex_ptr as *mut metal::MTLTexture);
            Some(wgpu::hal::metal::Device::texture_from_raw(
                mtl_tex,
                wgpu::TextureFormat::Bgra8Unorm,
                metal::MTLTextureType::D2,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width: pb.width,
                    height: pb.height,
                    depth: 1,
                },
            ))
        })
    }?;

    let desc = wgpu::TextureDescriptor {
        label: Some("prism_iosurface_zero_copy"),
        size: wgpu::Extent3d {
            width: pb.width.max(1),
            height: pb.height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    };
    Some(unsafe { device.create_texture_from_hal::<wgpu::hal::api::Metal>(raw_hal_tex?, &desc) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_test_row(frame: DecodedFrame, height: u32) -> Vec<u8> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
            .expect("no wgpu adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default(), None))
            .expect("request GPU device");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut renderer = VideoRenderer::new(&device, format);
        renderer.upload_frame(&device, &queue, &frame);
        let size = wgpu::Extent3d {
            width: 256,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("neutral ramp"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 1024,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let view = texture.create_view(&Default::default());
        let vp = VideoView::new(ViewScaleMode::Fit).viewport(
            [256, height],
            [renderer.video_width, renderer.video_height],
        );
        renderer.render(&queue, &mut encoder, &view, vp);
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::ImageCopyBuffer {
                buffer: &buffer,
                layout: wgpu::ImageDataLayout::default(),
            },
            wgpu::Extent3d { height: 1, ..size },
        );
        queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        device.poll(wgpu::Maintain::Wait);
        rx.recv().unwrap().unwrap();
        let pixels = slice.get_mapped_range().to_vec();
        pixels
    }

    #[test]
    #[ignore = "requires a GPU adapter, run with cargo test -p prism-client -- --include-ignored"]
    fn gpu_preserves_all_neutral_grays() {
        let frame = DecodedFrame::Yuv444 {
            width: 256,
            height: 1,
            y: (0..=255).collect(),
            u: vec![128; 256],
            v: vec![128; 256],
        };
        for (value, pixel) in (0..=255u8).zip(render_test_row(frame, 1).chunks_exact(4)) {
            assert_eq!(pixel, [value, value, value, 255]);
        }
    }

    #[test]
    #[ignore = "requires a GPU adapter"]
    fn gpu_keeps_thin_strokes_when_shrinking_and_tightens_enlarged_edges() {
        // A single linear sample at 3:1 would miss every one-pixel white line.
        let fine = DecodedFrame::Bgra8 {
            width: 768,
            height: 3,
            bgra: (0..768 * 3)
                .flat_map(|x| if x % 3 == 0 { [255; 4] } else { [0, 0, 0, 255] })
                .collect(),
        };
        for pixel in render_test_row(fine, 1).chunks_exact(4) {
            assert!((80..=100).contains(&pixel[0]), "{pixel:?}");
            assert_eq!(pixel[0], pixel[2]);
        }
        let edge = DecodedFrame::Yuv444 {
            width: 128,
            height: 1,
            y: (0..128).map(|x| if x < 64 { 0 } else { 255 }).collect(),
            u: vec![128; 128],
            v: vec![128; 128],
        };
        let row = render_test_row(edge, 2);
        // Bilinear enlargement would yield ~64 and ~191 at this edge.
        assert!((35..=45).contains(&row[127 * 4]));
        assert!((210..=220).contains(&row[128 * 4]));
        assert_eq!((row[126 * 4], row[129 * 4]), (0, 255));
    }

    #[test]
    fn retina_fit_rejects_letterbox_and_fill_crops_symmetrically() {
        let window = [3420, 2224];
        let video = [2560, 1440];
        let fit = VideoView::new(ViewScaleMode::Fit).viewport(window, video);
        assert_eq!(
            (fit.x, fit.y, fit.width, fit.height),
            (0., 150., 3420., 1924.)
        );
        assert_eq!(fit.map_pointer(1710., 1112.), Some((0.5, 0.5)));
        assert_eq!(fit.map_pointer(1., 149.), None);
        assert_eq!(fit.map_pointer(1., 2074.), None);
        assert_eq!(fit.map_pointer(3420., 150.), None);
        assert!(!fit.is_native_pixel_scale(2560, 1440));

        let fill = VideoView::new(ViewScaleMode::Fill).viewport(window, video);
        assert_eq!(
            (fill.x, fill.y, fill.width, fill.height),
            (0., 0., 3420., 2224.)
        );
        assert_eq!((fill.src_y, fill.src_h), (0., 1.));
        assert!(fill.src_x > 0. && (2. * fill.src_x + fill.src_w - 1.).abs() < 1e-6);
        assert_eq!(fill.map_pointer(0., 0.), Some((fill.src_x, 0.)));
        assert!((fill.map_pointer(1710., 1112.).unwrap().0 - 0.5).abs() < 1e-6);
    }

    #[test]
    fn pinch_anchors_remote_point_and_zoom_out_restores_fit() {
        let (window, video) = ([1280, 720], [2560, 1440]);
        let mut view = VideoView::new(ViewScaleMode::Fit);
        let fit = view.viewport(window, video);
        let anchor = Some([320., 240.]);
        view.zoom_at(window, video, 2., anchor);
        let zoom = view.viewport(window, video);
        let (x, y) = zoom.map_pointer(320., 240.).unwrap();
        assert!((x - 0.25).abs() < 1e-6 && (y - 1. / 3.).abs() < 1e-6);
        assert!(zoom.is_native_pixel_scale(2560, 1440));
        view.zoom_at(window, video, 0.25, anchor);
        assert_eq!(view.viewport(window, video), fit);
    }

    #[test]
    fn native_view_on_retina_never_grows_on_zoom_out() {
        let (window, video) = ([3420, 2224], [1920, 1080]);
        let mut view = VideoView::new(ViewScaleMode::Pixel1To1);
        view.zoom_at(window, video, 0.8, None);
        assert_eq!(view.viewport(window, video).width, 1920.);
        view.zoom_at(window, video, 1.25, None);
        assert_eq!(view.viewport(window, video).width, 2400.);
        view.zoom_at(window, video, 2., None);
        assert_eq!(view.mode, ViewScaleMode::Fit);
    }

    #[test]
    fn pan_uses_elapsed_time_and_stops_at_source_edge() {
        let pan = |fps: u32| {
            let mut view = VideoView::new(ViewScaleMode::Zoom(4.));
            let viewport = |v: VideoView| v.viewport([1280, 720], [2560, 1440]);
            for _ in 0..fps {
                assert!(view.pan_at_edge(viewport(view), [0., 360.], 1. / fps as f32));
            }
            let halfway = viewport(view);
            for _ in 0..fps {
                view.pan_at_edge(viewport(view), [0., 360.], 1. / fps as f32);
            }
            assert_eq!(viewport(view).src_x, 0.);
            assert!(!view.pan_at_edge(viewport(view), [0., 360.], 0.02));
            halfway
        };
        let (slow, fast) = (pan(30), pan(120));
        assert!((slow.src_x - 0.125).abs() < 1e-5);
        assert!((slow.src_x - fast.src_x).abs() < 1e-5);
        assert_eq!(slow.src_y, fast.src_y);
    }

    #[test]
    fn pixel_1to1_crops_with_exact_physical_pixels_and_maps_pointer() {
        // 2560x1664 remote desktop inside a 1280x800 physical client window, panned to (640, 400)
        let view = VideoView {
            mode: ViewScaleMode::Pixel1To1,
            center: [0.5, 800.0 / 1664.0],
        };
        let vp = view.viewport([1280, 800], [2560, 1664]);
        assert_eq!((vp.x, vp.y, vp.width, vp.height), (0.0, 0.0, 1280.0, 800.0));
        assert!((vp.src_x - 640.0 / 2560.0).abs() < 1e-6);
        assert!((vp.src_y - 400.0 / 1664.0).abs() < 1e-6);
        assert!((vp.src_w - 1280.0 / 2560.0).abs() < 1e-6);
        assert!((vp.src_h - 800.0 / 1664.0).abs() < 1e-6);

        // Top-left window pixel (0, 0) maps to remote pixel (640, 400)
        let (nx0, ny0) = vp.map_pointer(0.0, 0.0).expect("pointer in viewport");
        assert!((nx0 * 2560.0 - 640.0).abs() < 1e-3);
        assert!((ny0 * 1664.0 - 400.0).abs() < 1e-3);

        // Window pixel (100, 50) maps to remote pixel (740, 450) — exact 1:1 physical pixel step!
        let (nx1, ny1) = vp.map_pointer(100.0, 50.0).expect("pointer in viewport");
        assert!((nx1 * 2560.0 - 740.0).abs() < 1e-3);
        assert!((ny1 * 1664.0 - 450.0).abs() < 1e-3);
    }

    #[test]
    fn pixel_1to1_centers_when_window_larger_than_video() {
        let vp = VideoView::new(ViewScaleMode::Pixel1To1).viewport([2560, 1440], [1920, 1080]);
        assert_eq!(
            (vp.x, vp.y, vp.width, vp.height),
            (320.0, 180.0, 1920.0, 1080.0)
        );
        assert_eq!(
            (vp.src_x, vp.src_y, vp.src_w, vp.src_h),
            (0.0, 0.0, 1.0, 1.0)
        );
        assert!(vp.map_pointer(100.0, 100.0).is_none());
        let (nx, ny) = vp.map_pointer(320.0 + 960.0, 180.0 + 540.0).unwrap();
        assert!((nx - 0.5).abs() < 1e-5);
        assert!((ny - 0.5).abs() < 1e-5);
    }
}
