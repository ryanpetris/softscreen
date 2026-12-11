use std::collections::VecDeque;
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui_wgpu::ScreenDescriptor;
use wgpu::*;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::WindowEvent;
use winit::window::Window;

use crate::audio::{Audio, Figures};
use crate::capture::{Frame, Inbox};
use crate::decode::{Color, PixelFormat, VideoFormat};
use crate::media::stats::CastStats;
use crate::orientation::Orientation;
use crate::platform::{self, monotonic_now};
use crate::scale;
use crate::ui::{CopyInput, Ui, video_area};

/// How long after the latest frame the video counts as live. While it is
/// live, frame arrival drives redraws and the interface requests none.
const LIVE: Duration = Duration::from_millis(100);
/// Redraw interval for animations when no video arrives.
const ANIMATION_FRAME: Duration = Duration::from_millis(8);
const MAX_SURFACE_RETRY: Duration = Duration::from_secs(1);
const ORIENTATION_OFFSET: u64 = 32;
const CROP_OFFSET: u64 = ORIENTATION_OFFSET + 16;
const FULL_CROP: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

#[cfg(any(target_os = "windows", test))]
fn pending_paste_key(
    logical: &winit::keyboard::Key,
    physical: winit::keyboard::PhysicalKey,
    modifiers: winit::keyboard::ModifiersState,
) -> bool {
    use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

    // egui-winit falls back to the physical key on non-Latin layouts.
    let key = match logical.as_ref() {
        Key::Named(NamedKey::Paste) => Some(egui::Key::Paste),
        Key::Named(NamedKey::Insert) => Some(egui::Key::Insert),
        Key::Named(_) => return false,
        Key::Character(text) => egui::Key::from_name(text),
        _ => None,
    }
    .or(match physical {
        PhysicalKey::Code(KeyCode::KeyV) => Some(egui::Key::V),
        PhysicalKey::Code(KeyCode::Insert) => Some(egui::Key::Insert),
        PhysicalKey::Code(KeyCode::Paste) => Some(egui::Key::Paste),
        _ => None,
    });
    match key {
        Some(egui::Key::V) => {
            modifiers.control_key() && !modifiers.alt_key() && !modifiers.shift_key()
        }
        Some(egui::Key::Insert) => modifiers.shift_key() && !modifiers.control_key(),
        Some(egui::Key::Paste) => true,
        _ => false,
    }
}

#[cfg(any(target_os = "windows", test))]
fn dispatch_paste<T>(
    state: &mut T,
    input: fn(&T) -> &egui::RawInput,
    process_input: impl FnOnce(&mut T),
    paste: impl FnOnce(&mut T) -> bool,
) -> bool {
    if input(state)
        .events
        .iter()
        .any(|event| matches!(event, egui::Event::Copy | egui::Event::Cut))
    {
        process_input(state);
    }
    paste(state)
}

pub struct Renderer {
    // Drop `egui` (whose Wayland clipboard borrows the raw `wl_display`) and
    // the wgpu `surface` before `window` releases the display connection.
    egui: egui_winit::State,
    overlay: egui_wgpu::Renderer,
    config: SurfaceConfiguration,
    drawable: bool,
    copy_frame_if_empty: bool,
    #[cfg(target_os = "windows")]
    pending_text: Option<std::sync::Weak<str>>,
    unpainted: bool,
    #[cfg(target_os = "linux")]
    pointer_touch: Option<u64>,
    #[cfg(target_os = "android")]
    keyboard: Option<platform::Keyboard>,
    video: Option<Video>,
    pipeline: RenderPipeline,
    corners: Option<RenderPipeline>,
    sampler: Sampler,
    uniform: Buffer,
    orientation: Option<Orientation>,
    queue: Queue,
    device: Device,
    surface: Surface<'static>,
    instance: Instance,
    stats: Stats,
    last_frame: Option<Instant>,
    surface_retry: SurfaceRetry,
    /// Whether the window's corners are rounded.
    rounded: bool,
    /// Whether a frame has reached the surface.
    pub presented: bool,
    pub window: Arc<Window>,
}

fn window_side_limit(limit: u32, scale: f64) -> f64 {
    // Wayland configures windows in whole logical pixels.
    (f64::from(limit) / scale).floor()
}

fn drawable_size(size: PhysicalSize<u32>, limit: u32) -> bool {
    (1..=limit).contains(&size.width) && (1..=limit).contains(&size.height)
}

#[derive(Default)]
struct SurfaceRetry {
    at: Option<Instant>,
    delay: Duration,
}

impl SurfaceRetry {
    fn frame(
        &mut self,
        surface: CurrentSurfaceTexture,
        inbox: &Mutex<Inbox>,
    ) -> Result<(SurfaceTexture, Option<Frame>), Instant> {
        let minimum = match surface {
            CurrentSurfaceTexture::Success(output) | CurrentSurfaceTexture::Suboptimal(output) => {
                *self = Self::default();
                return Ok((output, inbox.lock().unwrap().take_active()));
            }
            // Some window systems never send an uncover event.
            CurrentSurfaceTexture::Occluded | CurrentSurfaceTexture::Validation => {
                MAX_SURFACE_RETRY
            }
            _ => ANIMATION_FRAME,
        };
        self.delay = (self.delay * 2).clamp(minimum, MAX_SURFACE_RETRY);
        let at = Instant::now() + self.delay;
        self.at = Some(at);
        Err(at)
    }
}

struct Video {
    format: VideoFormat,
    textures: [Option<Texture>; 3],
    bindings: BindGroup,
    color: Color,
}

/// The oriented frame rendered at decoded resolution into a buffer the
/// clipboard thread maps once the GPU finishes.
pub struct Snapshot {
    pub revision: u64,
    pub device: Device,
    pub buffer: Buffer,
    pub width: u32,
    pub height: u32,
    /// Bytes per row in `buffer`, padded to the copy alignment.
    pub stride: u32,
    pub bgra: bool,
}

impl Snapshot {
    pub fn read_rgba(&self, stop: &AtomicBool) -> Result<Vec<u8>, Box<dyn Error>> {
        let slice = self.buffer.slice(..);
        let (mapped, map_result) = mpsc::channel();
        slice.map_async(MapMode::Read, move |result| {
            let _ = mapped.send(result);
        });
        // Polls without waiting, since a waiting poll holds the device lock that
        // presenting a frame needs.
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err("clipboard is closed".into());
            }
            self.device.poll(PollType::Poll)?;
            if let Ok(result) = map_result.try_recv() {
                result?;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let row = self.width as usize * 4;
        let mut bytes = Vec::with_capacity(row * self.height as usize);
        for line in slice.get_mapped_range()?.chunks(self.stride as usize) {
            bytes.extend_from_slice(&line[..row]);
        }
        if self.bgra {
            for pixel in bytes.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(bytes)
    }

    #[cfg(not(target_os = "windows"))]
    pub fn encode_png(self, stop: &AtomicBool) -> Result<Vec<u8>, Box<dyn Error>> {
        let bytes = self.read_rgba(stop)?;
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fastest);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&bytes)?;
        writer.finish()?;
        Ok(png)
    }
}

/// How far back the statistics reach.
pub const WINDOW: Duration = Duration::from_secs(5);
/// How long after the latest frame the readout's figures count as stale.
pub const STALE: Duration = Duration::from_secs(1);

/// Receiver timings for one presented frame, in milliseconds.
pub struct Sample {
    /// When the present call was made, on the monotonic clock.
    pub at: Duration,
    /// Time from local receipt to the present call.
    pub latency: f32,
    /// Time from local receipt until the decoded planes are ready.
    pub prepare: f32,
    /// Time from then until the present call.
    pub render: f32,
    /// Time since the previous frame's present call.
    pub frame_time: f32,
}

/// Average, 99th percentile, and maximum of a measure over the window.
pub struct Spread {
    pub avg: f32,
    pub p99: f32,
    pub max: f32,
}

impl Spread {
    /// Sorts `values` and summarizes them.
    fn of(values: &mut [f32]) -> Self {
        values.sort_by(f32::total_cmp);
        Self {
            avg: values.iter().sum::<f32>() / values.len() as f32,
            p99: percentile(values, 0.99),
            max: values[values.len() - 1],
        }
    }
}

/// The smallest value with at least `fraction` of `sorted` at or below it.
fn percentile(sorted: &[f32], fraction: f32) -> f32 {
    let rank = (fraction * sorted.len() as f32).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Top of the latency graph: twice the median latency, rounded up to a
/// multiple of 5 ms so the scale changes in visible steps.
fn latency_top(median: f32) -> f32 {
    (median * 2.0 / 5.0).ceil().max(1.0) * 5.0
}

/// Figures over the window, refreshed once per second so they stay readable.
pub struct Summary {
    pub latency: Spread,
    pub prepare: Spread,
    pub render: Spread,
    pub frame_time: Spread,
    pub latency_top: f32,
}

#[derive(Default)]
pub struct Stats {
    started: Option<Duration>,
    frames: u32,
    /// When the latest frame was presented, on the monotonic clock.
    pub last_present: Option<Duration>,
    /// Frames presented within the window, oldest first.
    pub samples: VecDeque<Sample>,
    pub fps: Option<f64>,
    pub summary: Option<Summary>,
    /// Audio buffer depth in milliseconds and underrun count while audio
    /// plays, refreshed with the summary.
    pub audio: Option<Figures>,
    /// Transfer and network measurements of the current cast.
    pub cast: Option<CastStats>,
}

impl Stats {
    fn record(&mut self, now: Duration, [received, ready]: [Duration; 2], audio: &Audio) {
        let ms = |time: Duration| time.as_secs_f32() * 1000.0;
        if let (Some(prepare), Some(render), Some(last)) = (
            ready.checked_sub(received),
            now.checked_sub(ready),
            self.last_present,
        ) {
            while self
                .samples
                .front()
                .is_some_and(|sample| now.saturating_sub(sample.at) > WINDOW)
            {
                self.samples.pop_front();
            }
            self.samples.push_back(Sample {
                at: now,
                latency: ms(prepare + render),
                prepare: ms(prepare),
                render: ms(render),
                frame_time: ms(now.saturating_sub(last)),
            });
        }
        self.last_present = Some(now);
        self.frames += 1;
        let started = *self.started.get_or_insert(now);
        let elapsed = now.saturating_sub(started);
        if elapsed >= Duration::from_secs(1) {
            self.fps = Some(f64::from(self.frames) / elapsed.as_secs_f64());
            self.started = Some(now);
            self.frames = 0;
            self.summary = (!self.samples.is_empty()).then(|| self.summarize());
            self.audio = audio.readings().figures;
        }
    }

    fn summarize(&self) -> Summary {
        let values = |value: fn(&Sample) -> f32| self.samples.iter().map(value).collect::<Vec<_>>();
        let mut latency = values(|sample| sample.latency);
        Summary {
            latency: Spread::of(&mut latency),
            latency_top: latency_top(percentile(&latency, 0.5)),
            prepare: Spread::of(&mut values(|sample| sample.prepare)),
            render: Spread::of(&mut values(|sample| sample.render)),
            frame_time: Spread::of(&mut values(|sample| sample.frame_time)),
        }
    }
}

/// Returns the format to draw in when a surface with `caps` supports the
/// presentation and alpha modes the renderer needs.
fn surface_format(caps: &SurfaceCapabilities) -> Result<TextureFormat, String> {
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|format| {
            matches!(
                format,
                TextureFormat::Bgra8Unorm | TextureFormat::Rgba8Unorm
            )
        })
        .ok_or("Surface does not support Bgra8Unorm or Rgba8Unorm")?;
    if !caps.present_modes.contains(&platform::PRESENT_MODE) {
        let mode = format!("{:?}", platform::PRESENT_MODE).to_lowercase();
        return Err(format!("Surface does not support {mode} presentation"));
    }
    // Auto resolves to one of these, and wgpu panics if neither exists.
    if !caps.alpha_modes.iter().any(|mode| {
        matches!(
            mode,
            CompositeAlphaMode::Opaque | CompositeAlphaMode::Inherit
        )
    }) {
        return Err("Surface does not support opaque alpha".into());
    }
    Ok(format)
}

/// Opens a device on `adapter` when its surface supports what the renderer
/// needs, naming the adapter in any error.
async fn open(
    surface: &Surface<'_>,
    adapter: &Adapter,
) -> Result<(Device, Queue, TextureFormat, bool), String> {
    let info = adapter.get_info();
    let named = |message: String| format!("{} ({:?}): {message}", info.name, info.backend);
    let caps = surface.get_capabilities(adapter);
    let format = surface_format(&caps).map_err(named)?;
    let blend_corners = platform::ROUNDS_CORNERS
        && caps
            .alpha_modes
            .contains(&CompositeAlphaMode::PreMultiplied);
    let (device, queue) = adapter
        .request_device(&DeviceDescriptor {
            // The renderer stays within the downlevel limits apart from
            // texture size, as the surface and video textures can exceed
            // their texture size limit.
            required_limits: Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        })
        .await
        .map_err(|request| named(request.to_string()))?;
    Ok((device, queue, format, blend_corners))
}

/// Opens the first adapter that works, trying the preferred adapter's GPU
/// on other backends first and, with `software`, software adapters last.
async fn fallback(
    instance: &Instance,
    surface: &Surface<'_>,
    gpu: Option<(u32, u32)>,
    software: bool,
) -> Option<(Device, Queue, TextureFormat, bool)> {
    let mut adapters = instance.enumerate_adapters(Backends::all()).await;
    adapters.retain(|adapter| software || adapter.get_info().device_type != DeviceType::Cpu);
    adapters.sort_by_key(|adapter| {
        let info = adapter.get_info();
        (
            info.device_type == DeviceType::Cpu,
            Some((info.vendor, info.device)) != gpu,
        )
    });
    for adapter in adapters {
        if let Ok(opened) = open(surface, &adapter).await {
            let info = adapter.get_info();
            eprintln!("Using graphics adapter {} ({:?})", info.name, info.backend);
            return Some(opened);
        }
    }
    None
}

impl Renderer {
    pub fn max_video_side_px(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    pub async fn new(window: Arc<Window>) -> Result<Self, Box<dyn Error>> {
        let descriptor = InstanceDescriptor::new_without_display_handle();
        // FXC ships in the system directory, which Windows searches before
        // the working directory and the PATH, where a stray DXC could
        // otherwise break DirectX 12.
        #[cfg(target_os = "windows")]
        let descriptor = {
            let mut descriptor = descriptor;
            descriptor.backend_options.dx12.shader_compiler = Dx12Compiler::Fxc;
            descriptor
        };
        let instance = Instance::new(descriptor);
        let surface = instance.create_surface(window.clone())?;
        let preferred = instance
            .request_adapter(&RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await;
        let gpu = preferred.as_ref().ok().map(|adapter| {
            let info = adapter.get_info();
            (info.vendor, info.device)
        });
        let software = preferred
            .as_ref()
            .is_ok_and(|adapter| adapter.get_info().device_type == DeviceType::Cpu);
        let opened = match &preferred {
            Ok(adapter) => open(&surface, adapter).await,
            Err(request) => Err(request.to_string()),
        };
        // The preferred adapter can lack what the surface needs, such as a
        // Vulkan driver without mailbox presentation, while another backend
        // for the same GPU has it. A software renderer comes only after every
        // hardware adapter. Failing all, the error stays the preferred
        // adapter's.
        let (device, queue, format, blend_corners) = match opened {
            Ok(opened) if !software => opened,
            Ok(opened) => fallback(&instance, &surface, gpu, false)
                .await
                .unwrap_or(opened),
            Err(error) => fallback(&instance, &surface, gpu, true)
                .await
                .ok_or(error)?,
        };
        let size = window.inner_size();
        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: SurfaceColorSpace::Auto,
            width: size.width,
            height: size.height,
            present_mode: platform::PRESENT_MODE,
            desired_maximum_frame_latency: 1,
            // Opaque where offered, otherwise Inherit, which Android surfaces
            // use to take opacity from the window.
            alpha_mode: CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        let create_pipeline = |label, source: &str, blend| {
            let shader = device.create_shader_module(ShaderModuleDescriptor {
                label: Some(label),
                source: ShaderSource::Wgsl(source.into()),
            });
            device.create_render_pipeline(&RenderPipelineDescriptor {
                label: Some(label),
                layout: None,
                vertex: VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(FragmentState {
                    module: &shader,
                    entry_point: Some("fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(ColorTargetState {
                        format,
                        blend,
                        write_mask: ColorWrites::ALL,
                    })],
                }),
                primitive: PrimitiveState::default(),
                depth_stencil: None,
                multisample: MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let pipeline = create_pipeline("Video", include_str!("video.wgsl"), None);
        // Multiplies the colour and alpha already drawn by the shader's alpha.
        let multiply = BlendComponent {
            src_factor: BlendFactor::Zero,
            dst_factor: BlendFactor::SrcAlpha,
            operation: BlendOperation::Add,
        };
        let corners = blend_corners.then(|| {
            create_pipeline(
                "Window corners",
                include_str!("corners.wgsl"),
                Some(BlendState {
                    color: multiply,
                    alpha: multiply,
                }),
            )
        });
        let sampler = device.create_sampler(&SamplerDescriptor {
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            ..Default::default()
        });
        let uniform = device.create_buffer(&BufferDescriptor {
            label: Some("Video parameters"),
            size: CROP_OFFSET + 16,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let egui = egui_winit::State::new(
            egui::Context::default(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        let overlay = egui_wgpu::Renderer::new(&device, format, Default::default());
        let mut renderer = Self {
            window,
            instance,
            surface,
            config,
            drawable: false,
            copy_frame_if_empty: false,
            #[cfg(target_os = "windows")]
            pending_text: None,
            unpainted: false,
            #[cfg(target_os = "linux")]
            pointer_touch: None,
            #[cfg(target_os = "android")]
            keyboard: None,
            device,
            queue,
            pipeline,
            corners,
            sampler,
            uniform,
            orientation: None,
            video: None,
            egui,
            overlay,
            stats: Stats::default(),
            last_frame: None,
            surface_retry: SurfaceRetry::default(),
            rounded: false,
            presented: false,
        };
        renderer.update_window_limit();
        renderer.resize(size);
        Ok(renderer)
    }

    pub fn update_window_limit(&self) {
        let side = window_side_limit(self.max_video_side_px(), self.window.scale_factor());
        self.window
            .set_max_inner_size(Some(LogicalSize::new(side, side)));
    }

    pub fn resize(&mut self, mut size: PhysicalSize<u32>) {
        let limit = self.max_video_side_px();
        if size.width.max(size.height) > limit
            && self.window.fullscreen().is_none()
            && !self.window.is_maximized()
        {
            let scale = self.window.scale_factor();
            let logical = size.to_logical::<f64>(scale);
            let side = window_side_limit(limit, scale);
            let bounded = LogicalSize::new(logical.width.min(side), logical.height.min(side));
            size = self.window.request_inner_size(bounded).unwrap_or(size);
        }
        self.drawable = drawable_size(size, limit);
        if self.drawable {
            self.config.width = size.width;
            self.config.height = size.height;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn egui_ctx(&self) -> &egui::Context {
        self.egui.egui_ctx()
    }

    pub fn copy_text(&mut self, frame_if_empty: bool) {
        self.copy_frame_if_empty = frame_if_empty;
        self.egui.egui_input_mut().events.push(egui::Event::Copy);
    }

    pub fn paste_text(&mut self) -> Result<String, platform::casting::Error> {
        #[cfg(target_os = "windows")]
        if let Some(text) = self
            .pending_text
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            return Ok(text.to_string());
        }
        platform::paste_text(&mut self.egui)
    }

    #[cfg(target_os = "android")]
    pub fn paste_into_text_edit(&mut self) -> Result<(), platform::casting::Error> {
        let text = self.paste_text()?;
        if text.trim().is_empty() {
            return Err("No text on the clipboard".into());
        }
        self.egui
            .egui_input_mut()
            .events
            .push(egui::Event::Paste(text));
        Ok(())
    }

    /// Passes an event to egui and returns whether egui wants a redraw.
    pub fn window_event(
        &mut self,
        event: &WindowEvent,
        #[cfg(target_os = "windows")] modifiers: winit::keyboard::ModifiersState,
        #[cfg(target_os = "windows")] process_input: impl FnOnce(&mut Self),
    ) -> bool {
        #[cfg(target_os = "linux")]
        match event {
            WindowEvent::Touch(touch) => match touch.phase {
                winit::event::TouchPhase::Started => {
                    self.pointer_touch.get_or_insert(touch.id);
                }
                winit::event::TouchPhase::Ended | winit::event::TouchPhase::Cancelled
                    if self.pointer_touch == Some(touch.id) =>
                {
                    self.pointer_touch = None
                }
                _ => {}
            },
            // A mouse leave can follow the touch that replaced the pointer.
            WindowEvent::CursorLeft { .. } if self.pointer_touch.is_some() => return false,
            _ => {}
        }
        #[cfg(target_os = "windows")]
        if let WindowEvent::KeyboardInput { event: key, .. } = event
            && key.state.is_pressed()
            && pending_paste_key(&key.logical_key, key.physical_key, modifiers)
        {
            return dispatch_paste(
                self,
                |renderer| renderer.egui.egui_input(),
                process_input,
                |renderer| renderer.paste(event),
            );
        }
        self.egui.on_window_event(&self.window, event).repaint
    }

    #[cfg(target_os = "windows")]
    fn paste(&mut self, event: &WindowEvent) -> bool {
        if let Some(text) = self
            .pending_text
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            if !text.is_empty() {
                self.egui
                    .egui_input_mut()
                    .events
                    .push(egui::Event::Paste(text.replace("\r\n", "\n")));
            }
            return true;
        }
        self.egui.on_window_event(&self.window, event).repaint
    }

    pub fn zoom(&self, ui: &mut Ui, steps: f64) {
        if let Some(video) = &self.video
            && let Some(geometry) =
                ui.video_geometry(ui.video_top(&self.window), &self.screen(), video.format)
        {
            geometry.zoom(&mut ui.view, steps, geometry.center());
        }
    }

    fn screen(&self) -> ScreenDescriptor {
        ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point: egui_winit::pixels_per_point(self.egui.egui_ctx(), &self.window),
        }
    }

    fn write_crop(&self, crop: [f32; 4]) {
        let bytes = crop.map(f32::to_le_bytes);
        self.queue
            .write_buffer(&self.uniform, CROP_OFFSET, bytes.as_flattened());
    }

    pub fn live(&self) -> bool {
        self.last_frame.is_some_and(|at| at.elapsed() < LIVE)
    }

    pub fn retry_surface_now(&mut self) {
        self.surface_retry = SurfaceRetry::default();
    }

    pub fn clear_video(&mut self) {
        self.video = None;
        self.stats = Stats::default();
        self.last_frame = None;
    }

    // Applies pending input and its clipboard commands without presenting a frame.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn handle_input(
        &mut self,
        ui: &mut Ui,
        audio: &Audio,
        #[cfg(target_os = "windows")] clipboard: Option<&platform::clipboard::Clipboard>,
    ) {
        if !self.drawable {
            return;
        }
        let input = self.egui.take_egui_input(&self.window);
        let mut output = self.run_ui(
            input,
            ui,
            audio,
            &self.screen(),
            #[cfg(target_os = "windows")]
            clipboard,
        );
        for id in output.textures_delta.free.drain() {
            self.overlay.free_texture(&id);
        }
        self.unpainted = true;
    }

    fn run_ui(
        &mut self,
        input: egui::RawInput,
        ui: &mut Ui,
        audio: &Audio,
        screen: &ScreenDescriptor,
        #[cfg(target_os = "windows")] clipboard: Option<&platform::clipboard::Clipboard>,
    ) -> egui::FullOutput {
        let mode = self.video.as_ref().map(|video| video.format);
        let mut output = self.egui.egui_ctx().run_ui(input, |root| {
            ui.show(root, &self.window, mode, &self.stats, audio, screen);
        });
        let copied_text = output.platform_output.commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if !text.is_empty()),
        );
        if copied_text {
            ui.clipboard_revision = ui.clipboard_revision.wrapping_add(1);
        } else if self.copy_frame_if_empty {
            ui.copy = Some(CopyInput::Shortcut);
        }
        self.copy_frame_if_empty = false;
        #[cfg(target_os = "windows")]
        if let Some(clipboard) = clipboard {
            output.platform_output.commands.retain_mut(|command| {
                if let egui::OutputCommand::CopyText(text) = command {
                    if text.is_empty() {
                        ui.clipboard_revision = ui.clipboard_revision.wrapping_add(1);
                    }
                    self.pending_text = clipboard.queue_text(text);
                    return self.pending_text.is_none();
                }
                true
            });
        }
        #[cfg(target_os = "android")]
        for command in &output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = command
                && let Err(error) = platform::copy_text(text)
            {
                eprintln!("Cannot copy text: {error}");
            }
        }
        #[cfg(target_os = "android")]
        {
            use platform::Keyboard;

            // The activity owns keyboard focus so it can switch between the
            // native window and the PIN input connection.
            let ime = output.platform_output.ime.take();
            let keyboard = match &ime {
                None => Keyboard::Hidden,
                Some(_) if crate::ui::focused_pin_field(self.egui_ctx()) => Keyboard::Pin,
                Some(_) => Keyboard::Text,
            };
            if self.keyboard != Some(keyboard)
                || ime.is_some_and(|ime| ime.should_interrupt_composition)
            {
                match platform::set_keyboard(keyboard) {
                    Ok(()) => self.keyboard = Some(keyboard),
                    Err(error) => eprintln!("Cannot set keyboard: {error}"),
                }
            }
        }
        self.egui
            .handle_platform_output(&self.window, std::mem::take(&mut output.platform_output));
        for (id, deltas) in output.textures_delta.set.drain() {
            for delta in deltas {
                self.overlay
                    .update_texture(&self.device, &self.queue, id, &delta);
            }
        }
        output
    }

    /// Draws the latest frame and the interface, and returns when the
    /// interface needs the next redraw if no frame arrives first.
    pub fn draw(
        &mut self,
        inbox: &Mutex<Inbox>,
        ui: &mut Ui,
        audio: &Audio,
        #[cfg(target_os = "windows")] clipboard: Option<&platform::clipboard::Clipboard>,
    ) -> Option<Instant> {
        if !self.drawable {
            return None;
        }
        if let Some(at) = self.surface_retry.at.filter(|at| *at > Instant::now()) {
            return Some(at);
        }
        let rounded = (!platform::ROUNDS_CORNERS || self.corners.is_some())
            && ui.rounded_corners(&self.window);
        if self.rounded != rounded {
            self.rounded = rounded;
            // Only corners Softscreen rounds need a surface the compositor
            // blends with per-pixel alpha.
            if self.corners.is_some() {
                self.config.alpha_mode = if rounded {
                    CompositeAlphaMode::PreMultiplied
                } else {
                    CompositeAlphaMode::Auto
                };
                self.surface.configure(&self.device, &self.config);
            }
            platform::round_corners(&self.window, rounded);
        }
        let surface = self.surface.get_current_texture();
        match surface {
            CurrentSurfaceTexture::Outdated => self.resize(self.window.inner_size()),
            CurrentSurfaceTexture::Lost => {
                if let Ok(surface) = self.instance.create_surface(self.window.clone()) {
                    self.surface = surface;
                    self.resize(self.window.inner_size());
                }
            }
            _ => {}
        }
        let (output, frame) = match self.surface_retry.frame(surface, inbox) {
            Ok(frame) => frame,
            Err(at) => return Some(at),
        };
        let timing = frame.and_then(|frame| {
            let format = frame.layout.format;
            let max = self.max_video_side_px();
            let too_large = format.width.max(format.height) > max;
            let usable = !too_large && frame.layout.fits(frame.bytes.len());
            if too_large {
                self.clear_video();
                ui.video_limit = Some(max);
            } else if usable {
                ui.video_limit = None;
                if self.video.as_ref().is_some_and(|v| v.format != format) {
                    self.stats = Stats::default();
                }
                self.upload(&frame);
            }
            inbox.lock().unwrap().spare = frame.bytes;
            usable.then_some([frame.received, frame.ready])
        });
        if ui.settings.stats {
            self.stats.cast = inbox.lock().unwrap().cast_stats();
        }

        let view = output
            .texture
            .create_view(&TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        let screen = self.screen();
        let input = self.egui.take_egui_input(&self.window);
        let mut repaint = None;
        let mut paint = Vec::new();
        let mut free = Vec::new();
        let mut callback_commands = Vec::new();
        // Pointer events still update the video input while the controls are hidden.
        let unpainted = std::mem::take(&mut self.unpainted);
        if self.video.is_none() || ui.visible(&self.window) || !input.events.is_empty() || unpainted
        {
            let mut output = self.run_ui(
                input,
                ui,
                audio,
                &screen,
                #[cfg(target_os = "windows")]
                clipboard,
            );
            repaint = output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|viewport| viewport.repaint_delay);
            paint = self
                .egui
                .egui_ctx()
                .tessellate(output.shapes, output.pixels_per_point);
            free.extend(output.textures_delta.free.drain());
        }
        if !paint.is_empty() {
            callback_commands = self.overlay.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                &paint,
                &screen,
            );
        }
        let top = ui.video_top(&self.window);
        let area = video_area(top, &screen);
        let top_px = self.config.height - area[1];
        let orientation = ui.orientation();
        if self.orientation != Some(orientation) {
            let uniform = orientation.uv_rows().map(f32::to_le_bytes);
            self.queue
                .write_buffer(&self.uniform, ORIENTATION_OFFSET, uniform.as_flattened());
            self.orientation = Some(orientation);
        }

        {
            let mut pass = encoder
                .begin_render_pass(&RenderPassDescriptor {
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::Clear(wgpu::Color::BLACK),
                            store: StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            if let Some(video) = &self.video
                && let Some(geometry) = ui.video_geometry(top, &screen, video.format)
            {
                let ([x, y, width, height], crop) = scale::clip(geometry.place(ui.view), area);
                self.write_crop(crop);
                pass.set_viewport(x, y + top_px as f32, width, height, 0.0, 1.0);
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &video.bindings, &[]);
                pass.draw(0..3, 0..1);
            }
            if !paint.is_empty() {
                self.overlay.render(&mut pass, &paint, &screen);
            }
            // The layout can change while the interface is drawn, and a frame
            // that switched to immersive keeps its corners.
            if let Some(corners) = &self.corners
                && rounded
                && ui.rounded_corners(&self.window)
            {
                let style = self.egui.egui_ctx().global_style();
                let radius =
                    f32::from(style.visuals.window_corner_radius.nw) * screen.pixels_per_point;
                pass.set_pipeline(corners);
                pass.set_scissor_rect(0, 0, self.config.width, self.config.height);
                for (mirror, x) in [(0, 0.0), (1, self.config.width as f32 - radius)] {
                    pass.set_viewport(x, 0.0, radius, radius, 0.0, 1.0);
                    pass.draw(0..3, mirror..mirror + 1);
                }
            }
        }
        self.queue
            .submit(callback_commands.into_iter().chain([encoder.finish()]));
        let now = monotonic_now();
        self.window.pre_present_notify();
        self.queue.present(output);
        if let Some(timing) = timing {
            self.stats.record(now, timing, audio);
            self.last_frame = Some(Instant::now());
        }
        for id in free {
            self.overlay.free_texture(&id);
        }
        #[cfg(target_os = "android")]
        if !self.presented && platform::show_window().is_err() {
            return Some(Instant::now() + ANIMATION_FRAME);
        }
        self.presented = true;
        let floor = if self.live() { LIVE } else { ANIMATION_FRAME };
        let next = repaint.and_then(|delay| Instant::now().checked_add(delay.max(floor)));
        // Once frames stop, the readout replaces their figures with
        // placeholders and still follows the connection.
        let readout = self
            .last_frame
            .filter(|_| ui.settings.stats)
            .map(|at| if at.elapsed() < STALE { at } else { Instant::now() } + STALE);
        next.into_iter().chain(readout).min()
    }

    /// Renders the current frame at its oriented dimensions and copies it
    /// into a mappable buffer, or returns `None` while there is no frame.
    pub fn snapshot(&self, revision: u64) -> Option<Snapshot> {
        let video = self.video.as_ref()?;
        let [width, height] = self
            .orientation?
            .size([video.format.width, video.format.height]);
        let size = Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let stride = (width * 4).next_multiple_of(COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer_size = u64::from(stride) * u64::from(height);
        if buffer_size > self.device.limits().max_buffer_size {
            eprintln!("Cannot copy a {width}x{height} frame into a GPU readback buffer");
            return None;
        }
        let texture = self.device.create_texture(&TextureDescriptor {
            label: Some("Snapshot"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: self.config.format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = self.device.create_buffer(&BufferDescriptor {
            label: Some("Snapshot"),
            size: buffer_size,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.write_crop(FULL_CROP);
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        {
            let view = texture.create_view(&TextureViewDescriptor::default());
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(wgpu::Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &video.bindings, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            TexelCopyBufferInfo {
                buffer: &buffer,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            size,
        );
        self.queue.submit([encoder.finish()]);
        Some(Snapshot {
            revision,
            device: self.device.clone(),
            buffer,
            width: size.width,
            height: size.height,
            stride,
            bgra: self.config.format == TextureFormat::Bgra8Unorm,
        })
    }

    fn upload(&mut self, frame: &Frame) {
        let layout_changed = self
            .video
            .as_ref()
            .is_none_or(|video| video.format != frame.layout.format);
        if layout_changed {
            if self.video.is_none() {
                self.stats = Stats::default();
            }
            let textures = frame.layout.planes.map(|plane| {
                plane.map(|plane| {
                    self.device.create_texture(&TextureDescriptor {
                        label: Some("Video plane"),
                        size: Extent3d {
                            width: plane.width,
                            height: plane.height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: TextureDimension::D2,
                        format: match plane.channels {
                            1 => TextureFormat::R8Unorm,
                            2 => TextureFormat::Rg8Unorm,
                            _ => unreachable!(),
                        },
                        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
                        view_formats: &[],
                    })
                })
            });
            // The shader skips unused planes. Bind the luma view to their slots.
            let views = textures.each_ref().map(|texture| {
                texture
                    .as_ref()
                    .or(textures[0].as_ref())
                    .unwrap()
                    .create_view(&TextureViewDescriptor::default())
            });
            let bindings = self.device.create_bind_group(&BindGroupDescriptor {
                label: Some("Video planes"),
                layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(&views[0]),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::TextureView(&views[1]),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::TextureView(&views[2]),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::Sampler(&self.sampler),
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: self.uniform.as_entire_binding(),
                    },
                ],
            });
            self.video = Some(Video {
                format: frame.layout.format,
                textures,
                bindings,
                color: frame.color,
            });
        }
        let video = self.video.as_mut().unwrap();
        if layout_changed || video.color != frame.color {
            let (y_offset, y_scale, chroma_scale) = if frame.color.full_range {
                (0.0f32, 1.0f32, 1.0f32)
            } else {
                (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0)
            };
            let kind = u32::from(frame.layout.format.pixel == PixelFormat::Nv12);
            let words = [
                frame.color.kr.to_bits(),
                frame.color.kb.to_bits(),
                y_offset.to_bits(),
                y_scale.to_bits(),
                chroma_scale.to_bits(),
                kind,
            ];
            let uniform = words.map(u32::to_le_bytes);
            self.queue
                .write_buffer(&self.uniform, 0, uniform.as_flattened());
            video.color = frame.color;
        }
        for (plane, texture) in frame
            .layout
            .planes
            .into_iter()
            .flatten()
            .zip(video.textures.iter().flatten())
        {
            self.queue.write_texture(
                texture.as_image_copy(),
                &frame.bytes[plane.offset..],
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(plane.stride),
                    rows_per_image: None,
                },
                texture.size(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ANIMATION_FRAME, MAX_SURFACE_RETRY, SurfaceRetry, latency_top, percentile, surface_format,
    };
    use crate::capture::{Inbox, Session, tests::frame};
    use crate::platform;
    use std::sync::Mutex;
    use wgpu::CurrentSurfaceTexture;
    use wgpu::{CompositeAlphaMode, SurfaceCapabilities, TextureFormat};

    #[test]
    fn pending_text_uses_windows_paste_shortcuts() {
        use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey};
        let paste =
            |key, code: KeyCode, modifiers| super::pending_paste_key(&key, code.into(), modifiers);
        let v = Key::Character("v".into());
        let insert = Key::Named(NamedKey::Insert);
        assert!(paste(v.clone(), KeyCode::KeyV, ModifiersState::CONTROL));
        assert!(!paste(v, KeyCode::KeyV, ModifiersState::empty()));
        assert!(paste(
            insert.clone(),
            KeyCode::Insert,
            ModifiersState::SHIFT
        ));
        assert!(!paste(
            insert,
            KeyCode::Insert,
            ModifiersState::CONTROL | ModifiersState::SHIFT
        ));
        assert!(paste(
            Key::Named(NamedKey::Paste),
            KeyCode::Paste,
            ModifiersState::empty()
        ));
        assert!(paste(
            Key::Character("\u{043c}".into()),
            KeyCode::KeyV,
            ModifiersState::CONTROL
        ));
    }

    #[test]
    fn paste_after_queued_copy_uses_selection() {
        paste_after_queued_write(egui::Event::Copy);
    }

    #[test]
    fn paste_after_queued_cut_uses_selection() {
        paste_after_queued_write(egui::Event::Cut);
    }

    fn paste_after_queued_write(write: egui::Event) {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("text");
        struct Editor {
            input: egui::RawInput,
            contents: String,
            clipboard: String,
        }
        let mut editor = Editor {
            input: Default::default(),
            contents: String::from("selected"),
            clipboard: String::from("stale"),
        };
        let pass = |editor: &mut Editor| {
            let mut output = ctx.run_ui(editor.input.take(), |ui| {
                ui.add(egui::TextEdit::singleline(&mut editor.contents).id(id));
            });
            for command in output.platform_output.commands.drain(..) {
                if let egui::OutputCommand::CopyText(text) = command {
                    editor.clipboard = text;
                }
            }
            output.drop_without_applying_deltas();
        };
        pass(&mut editor);
        ctx.memory_mut(|memory| memory.request_focus(id));
        let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::default(),
                egui::text::CCursor::end_of_str(&editor.contents),
            )));
        state.store(&ctx, id);

        editor.input.events.push(write.clone());
        super::dispatch_paste(
            &mut editor,
            |editor| &editor.input,
            pass,
            |editor| {
                editor
                    .input
                    .events
                    .push(egui::Event::Paste(editor.clipboard.clone()));
                true
            },
        );
        pass(&mut editor);
        assert_eq!(editor.contents, "selected", "{write:?} then Paste");
    }

    #[test]
    fn drawable_dimensions_fit_the_device() {
        use winit::dpi::PhysicalSize;
        assert_eq!(super::window_side_limit(16384, 1.5), 10922.0);
        for (width, height, valid) in [(0, 1, false), (8, 8, true), (9, 4, false), (4, 9, false)] {
            assert_eq!(
                super::drawable_size(PhysicalSize::new(width, height), 8),
                valid
            );
        }
    }

    #[test]
    fn failed_acquisition_keeps_the_latest_slide_until_recovery_or_retirement() {
        let inbox = Mutex::new(Inbox::default());
        inbox.lock().unwrap().set_session(Session::Active(1));
        assert!(inbox.lock().unwrap().publish(frame(1, 10)));

        let mut retry = SurfaceRetry::default();
        assert!(retry.frame(CurrentSurfaceTexture::Timeout, &inbox).is_err());
        assert_eq!(retry.delay, ANIMATION_FRAME);
        assert!(!inbox.lock().unwrap().publish(frame(1, 20)));
        assert!(
            retry
                .frame(CurrentSurfaceTexture::Occluded, &inbox)
                .is_err()
        );
        assert_eq!(retry.delay, MAX_SURFACE_RETRY);
        assert_eq!(inbox.lock().unwrap().take_active().unwrap().bytes[0], 20);

        assert!(inbox.lock().unwrap().publish(frame(1, 30)));
        for _ in 0..10 {
            assert!(retry.frame(CurrentSurfaceTexture::Timeout, &inbox).is_err());
        }
        assert_eq!(retry.delay, MAX_SURFACE_RETRY);
        let mut inbox = inbox.lock().unwrap();
        inbox.retire(1);
        assert!(inbox.take_active().is_none());
        assert!(inbox.publish(frame(2, 40)));
        inbox.set_session(Session::Active(2));
        assert_eq!(inbox.take_active().unwrap().bytes[0], 40);
    }

    #[test]
    fn an_adapter_qualifies_only_with_the_platform_present_mode() {
        let mut caps = SurfaceCapabilities {
            formats: vec![TextureFormat::Bgra8Unorm],
            present_modes: vec![platform::PRESENT_MODE],
            alpha_modes: vec![CompositeAlphaMode::Opaque],
            ..Default::default()
        };
        assert_eq!(surface_format(&caps), Ok(TextureFormat::Bgra8Unorm));
        caps.present_modes = vec![wgpu::PresentMode::Fifo];
        assert!(surface_format(&caps).is_err());
    }

    #[test]
    fn percentile_takes_the_nearest_rank() {
        let sorted: Vec<f32> = (1..=200).map(|value| value as f32).collect();
        assert_eq!(percentile(&sorted, 0.99), 198.0);
        assert_eq!(percentile(&sorted[..1], 0.99), 1.0);
    }

    #[test]
    fn latency_top_doubles_the_median_up_to_a_multiple_of_five() {
        assert_eq!(latency_top(11.6), 25.0);
        assert_eq!(latency_top(10.0), 20.0);
        assert_eq!(latency_top(0.0), 5.0);
    }
}
