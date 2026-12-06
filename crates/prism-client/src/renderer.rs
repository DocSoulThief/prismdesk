use crate::decoder::DecodedFrame;
use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

const VIDEO_SHADER_WGSL: &str = r#"
struct Uniforms {
    // 0 = YUV 4:4:4 Full-Range BT.709, 1 = RGBA8 direct, 2 = BGRA8 native (zero CPU swizzle)
    mode: u32,
    // 1 if render target is an sRGB format (convert sRGB -> linear before output)
    output_is_srgb: u32,
    _pad0: u32,
    _pad1: u32,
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

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var rgb: vec3<f32>;
    if (u.mode == 0u) {
        // Exact ITU-R BT.709 Full-Range YUV 4:4:4 -> sRGB
        let y  = textureSample(tex_y, samp, in.uv).r;
        let cb = textureSample(tex_u, samp, in.uv).r - 0.5;
        let cr = textureSample(tex_v, samp, in.uv).r - 0.5;
        let r = clamp(y + 1.5748 * cr, 0.0, 1.0);
        let g = clamp(y - 0.187324 * cb - 0.468124 * cr, 0.0, 1.0);
        let b = clamp(y + 1.8556 * cb, 0.0, 1.0);
        rgb = vec3<f32>(r, g, b);
    } else if (u.mode == 1u) {
        rgb = textureSample(tex_rgba, samp, in.uv).rgb;
    } else {
        // BGRA8 raw bytes uploaded to Rgba8Unorm -> swap .bgr on GPU at zero CPU cost!
        rgb = textureSample(tex_rgba, samp, in.uv).bgr;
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
    _pad0: u32,
    _pad1: u32,
    uv_rect: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewScaleMode {
    /// Aspect-ratio-preserving fit inside the client window.
    #[default]
    Fit,
    /// Strict 1:1 physical pixel mapping (zero fractional scaling blur for small text & 1px lines).
    Pixel1To1,
}

/// Physical pixel rectangle where the remote desktop video is rendered inside the client window,
/// together with the normalized source UV sub-rectangle being displayed.
#[derive(Debug, Clone, Copy)]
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
    /// Compute viewport for either `Fit` or `Pixel1To1` mode.
    /// `pan_x` / `pan_y` are in remote source pixels (centered when `None` or clamped to valid range).
    pub fn compute_with_mode(
        win_w: u32,
        win_h: u32,
        video_w: u32,
        video_h: u32,
        mode: ViewScaleMode,
        pan_x: f32,
        pan_y: f32,
    ) -> Self {
        if win_w == 0 || win_h == 0 || video_w == 0 || video_h == 0 {
            return Self::default();
        }
        match mode {
            ViewScaleMode::Fit => Self::compute(win_w, win_h, video_w, video_h),
            ViewScaleMode::Pixel1To1 => {
                let ww = win_w as f32;
                let wh = win_h as f32;
                let vw = video_w as f32;
                let vh = video_h as f32;
                // Render at exact 1:1 physical pixels: crop if window < video, center if window >= video
                let rw = vw.min(ww).floor().max(1.0);
                let rh = vh.min(wh).floor().max(1.0);
                let rx = ((ww - rw) * 0.5).floor().max(0.0);
                let ry = ((wh - rh) * 0.5).floor().max(0.0);
                let max_pan_x = (vw - rw).max(0.0);
                let max_pan_y = (vh - rh).max(0.0);
                let px = pan_x.clamp(0.0, max_pan_x).floor();
                let py = pan_y.clamp(0.0, max_pan_y).floor();
                Self {
                    x: rx,
                    y: ry,
                    width: rw,
                    height: rh,
                    src_x: px / vw,
                    src_y: py / vh,
                    src_w: rw / vw,
                    src_h: rh / vh,
                }
            }
        }
    }

    /// Compute aspect-ratio-preserving letterbox viewport inside `(win_w, win_h)`.
    pub fn compute(win_w: u32, win_h: u32, video_w: u32, video_h: u32) -> Self {
        if win_w == 0 || win_h == 0 || video_w == 0 || video_h == 0 {
            return Self::default();
        }
        let ww = win_w as f32;
        let wh = win_h as f32;
        let vw = video_w as f32;
        let vh = video_h as f32;
        let scale = (ww / vw).min(wh / vh);
        let rw = (vw * scale).round().max(1.0);
        let rh = (vh * scale).round().max(1.0);
        let rx = ((ww - rw) * 0.5).floor().max(0.0);
        let ry = ((wh - rh) * 0.5).floor().max(0.0);
        Self {
            x: rx,
            y: ry,
            width: rw,
            height: rh,
            src_x: 0.0,
            src_y: 0.0,
            src_w: 1.0,
            src_h: 1.0,
        }
    }

    /// Map a physical window pointer coordinate `(px, py)` to normalized remote desktop `[0.0, 1.0]`.
    pub fn map_pointer(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        if px < self.x || px > self.x + self.width || py < self.y || py > self.y + self.height {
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
    pub nearest_sampling: bool,
    pub scale_mode: ViewScaleMode,
    pub pan_x: f32,
    pub pan_y: f32,
    current_mode: u32,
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
            _pad0: 0,
            _pad1: 0,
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
            nearest_sampling: true,
            scale_mode: ViewScaleMode::Fit,
            pan_x: 0.0,
            pan_y: 0.0,
            current_mode: 1,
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
        if self.video_width == w && self.video_height == h {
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
        }
    }

    pub fn render(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        win_w: u32,
        win_h: u32,
    ) -> VideoViewport {
        let vp = VideoViewport::compute_with_mode(
            win_w,
            win_h,
            self.video_width,
            self.video_height,
            self.scale_mode,
            self.pan_x,
            self.pan_y,
        );

        let uni = VideoUniforms {
            mode: self.current_mode,
            output_is_srgb: u32::from(self.output_is_srgb),
            _pad0: 0,
            _pad1: 0,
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
            let use_nearest = self.nearest_sampling || self.scale_mode == ViewScaleMode::Pixel1To1;
            let bg = if use_nearest {
                &self.bind_group_nearest
            } else {
                &self.bind_group_linear
            };
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..3, 0..1);
        }

        vp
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_1to1_crops_with_exact_physical_pixels_and_maps_pointer() {
        // 2560x1664 remote desktop inside a 1280x800 physical client window, panned to (640, 400)
        let vp = VideoViewport::compute_with_mode(
            1280,
            800,
            2560,
            1664,
            ViewScaleMode::Pixel1To1,
            640.0,
            400.0,
        );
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
        let vp = VideoViewport::compute_with_mode(
            2560,
            1440,
            1920,
            1080,
            ViewScaleMode::Pixel1To1,
            100.0,
            100.0,
        );
        assert_eq!((vp.x, vp.y, vp.width, vp.height), (320.0, 180.0, 1920.0, 1080.0));
        assert_eq!((vp.src_x, vp.src_y, vp.src_w, vp.src_h), (0.0, 0.0, 1.0, 1.0));
        assert!(vp.map_pointer(100.0, 100.0).is_none());
        let (nx, ny) = vp.map_pointer(320.0 + 960.0, 180.0 + 540.0).unwrap();
        assert!((nx - 0.5).abs() < 1e-5);
        assert!((ny - 0.5).abs() < 1e-5);
    }
}
