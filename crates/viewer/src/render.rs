//! Отрисовка кадра NV12 через wgpu: две текстуры (Y и UV), шейдер переводит в RGB,
//! картинка вписывается в окно с сохранением пропорций (чёрные поля).

use crate::frame::{ColorParams, Frame};

struct VideoTextures {
    y: wgpu::Texture,
    uv: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    srgb_target: bool,
    video: Option<VideoTextures>,
}

impl Renderer {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, target: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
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
            label: Some("nv12"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nv12"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nv12 params"),
            size: std::mem::size_of::<ColorParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device: device.clone(),
            queue: queue.clone(),
            pipeline,
            layout,
            sampler,
            params,
            srgb_target: target.is_srgb(),
            video: None,
        }
    }

    /// Размер последнего загруженного кадра.
    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.video.as_ref().map(|v| (v.width, v.height))
    }

    /// Забывает кадр: следующий `draw` рисует чёрный фон.
    pub fn clear(&mut self) {
        self.video = None;
    }

    /// Загружает кадр в текстуры (пересоздаёт их при смене размера).
    pub fn upload(&mut self, frame: &Frame) -> Result<(), String> {
        frame.validate()?;
        let (cw, ch) = frame.chroma_size();
        if self.video_size() != Some((frame.width, frame.height)) {
            self.video = Some(self.create_textures(frame.width, frame.height));
        }
        let v = self.video.as_ref().expect("текстуры созданы");
        let copy = |texture: &wgpu::Texture, offset: usize, w: u32, h: u32| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.data[offset..],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(frame.stride),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        };
        copy(&v.y, 0, frame.width, frame.height);
        copy(&v.uv, frame.uv_offset, cw, ch);
        let params = ColorParams::new(frame.color, frame.height, self.srgb_target);
        self.queue
            .write_buffer(&self.params, 0, bytemuck::bytes_of(&params));
        Ok(())
    }

    fn create_textures(&self, width: u32, height: u32) -> VideoTextures {
        let texture = |label, w, h, format| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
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
        let y = texture("y", width, height, wgpu::TextureFormat::R8Unorm);
        let uv = texture(
            "uv",
            width.div_ceil(2),
            height.div_ceil(2),
            wgpu::TextureFormat::Rg8Unorm,
        );
        let y_view = y.create_view(&Default::default());
        let uv_view = uv.create_view(&Default::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.params.as_entire_binding(),
                },
            ],
        });
        VideoTextures {
            y,
            uv,
            bind_group,
            width,
            height,
        }
    }

    /// Рисует последний кадр в `target` размера `size`; без кадра – чёрный фон.
    pub fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nv12"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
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
        let Some(v) = &self.video else {
            return;
        };
        let (x, y, w, h) = letterbox((v.width, v.height), size);
        if w < 1.0 || h < 1.0 {
            return;
        }
        pass.set_viewport(x, y, w, h, 0.0, 1.0);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &v.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// Прямоугольник картинки внутри окна с сохранением пропорций, по центру.
pub fn letterbox(video: (u32, u32), target: (u32, u32)) -> (f32, f32, f32, f32) {
    let (vw, vh) = (video.0 as f32, video.1 as f32);
    let (tw, th) = (target.0 as f32, target.1 as f32);
    let scale = (tw / vw).min(th / vh);
    let (w, h) = ((vw * scale).round(), (vh * scale).round());
    (((tw - w) / 2.0).floor(), ((th - h) / 2.0).floor(), w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_keeps_aspect() {
        // Вертикальное видео в широком окне: поля слева и справа.
        assert_eq!(
            letterbox((500, 1080), (1920, 1080)),
            (710.0, 0.0, 500.0, 1080.0)
        );
        // Горизонтальное в вертикальном: поля сверху и снизу.
        assert_eq!(
            letterbox((1920, 888), (960, 1000)),
            (0.0, 278.0, 960.0, 444.0)
        );
        assert_eq!(letterbox((100, 100), (100, 100)), (0.0, 0.0, 100.0, 100.0));
    }

    /// Рисует кадр из четырёх цветных четвертей вне экрана и читает пиксели.
    /// Нужна видеокарта или программный адаптер (WARP на Windows, lavapipe на Linux);
    /// без них тест пропускается.
    #[test]
    fn renders_nv12_quadrants() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                force_fallback_adapter: false,
                ..Default::default()
            }))
        else {
            eprintln!("нет адаптера wgpu – тест пропущен");
            return;
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
        let (tw, th) = (64u32, 32u32);
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut r = Renderer::new(&device, &queue, format);

        // Кадр 16×8: слева красный, справа синий; снизу (строки 4–7) – белый и зелёный.
        let (w, h) = (16u32, 8u32);
        let mut f = Frame::solid(w, h, 0, 0, 0);
        f.color = stream::ColorInfo {
            full_range: false,
            matrix: 1,
        };
        let px = |x: u32, y: u32| match (x < w / 2, y < h / 2) {
            (true, true) => (63u8, 102u8, 240u8), // красный
            (false, true) => (32, 240, 118),      // синий
            (true, false) => (235, 128, 128),     // белый
            (false, false) => (173, 42, 26),      // зелёный
        };
        for y in 0..h {
            for x in 0..w {
                f.data[(y * f.stride + x) as usize] = px(x, y).0;
            }
        }
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                let (_, u, v) = px(x * 2, y * 2);
                let at = f.uv_offset + (y * f.stride + x * 2) as usize;
                f.data[at] = u;
                f.data[at + 1] = v;
            }
        }
        r.upload(&f).unwrap();

        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (tw * th * 4) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&Default::default());
        r.draw(&mut enc, &view, (tw, th));
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(tw * 4),
                    rows_per_image: Some(th),
                },
            },
            wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        buffer.map_async(wgpu::MapMode::Read, .., |r| r.unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let data = buffer.get_mapped_range(..).unwrap().to_vec();
        let at = |x: u32, y: u32| {
            let i = ((y * tw + x) * 4) as usize;
            [data[i], data[i + 1], data[i + 2], data[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 3]| a[..3].iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 4);
        // Кадр 2:1 в окне 2:1 – на весь экран. Центры четвертей:
        assert!(near(at(16, 8), [255, 0, 0]), "красный: {:?}", at(16, 8));
        assert!(near(at(48, 8), [0, 0, 255]), "синий: {:?}", at(48, 8));
        assert!(near(at(16, 24), [255, 255, 255]), "белый: {:?}", at(16, 24));
        assert!(near(at(48, 24), [0, 255, 0]), "зелёный: {:?}", at(48, 24));
    }
}
