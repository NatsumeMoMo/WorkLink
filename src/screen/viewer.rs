use super::MAX_PASTE_BYTES;
use super::{
    Button, Command, DESKTOP_SWITCHED, DesktopSwitched, Display, Header, Input, Point, Quality,
    Size, VERSION, codec::Decoded, flow::FlowControl,
};
use crate::{
    client,
    config::Store,
    protocol::{self, Request},
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::{self, Color32, Key, Modifiers, Pos2, Rect, RichText, Stroke, Vec2};
use std::{
    collections::BTreeSet,
    io::ErrorKind,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::mpsc};
use tokio_util::sync::CancellationToken;

const SURFACE: Color32 = Color32::from_rgb(10, 14, 21);
const PANEL: Color32 = Color32::from_rgb(22, 29, 40);
const TEXT_DIM: Color32 = Color32::from_rgb(151, 169, 189);
const ACCENT: Color32 = Color32::from_rgb(111, 206, 194);

pub fn run(store: Store, device: String) -> Result<()> {
    let name = store.peer(&device)?.name;
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([660.0, 430.0])
            .with_icon(egui::IconData {
                rgba: crate::ui::icon_pixels(64),
                width: 64,
                height: 64,
            }),
        ..Default::default()
    };
    eframe::run_native(
        &format!("{name} · WorkLink 远控"),
        options,
        Box::new(move |cc| {
            crate::ui::configure(&cc.egui_ctx);
            Ok(Box::new(Viewer::new(store, device, name, &cc.egui_ctx)?))
        }),
    )
    .map_err(|error| anyhow::anyhow!("无法打开远控窗口：{error}"))
}

enum Event {
    Connected {
        display: Display,
        backend: String,
        locked: bool,
        clipboard_text: bool,
        frame_flow: bool,
    },
    Frame(Decoded, Timing),
    LinkLatency(f32),
    Display(Display),
    Cursor(Option<Point>),
    Notice {
        message: String,
        error: bool,
    },
    Switching,
    Ended(String),
}

#[derive(Clone, Copy, Default)]
struct Timing {
    capture: Option<f32>,
    encode: Option<f32>,
    wire: f32,
    decode: f32,
}

struct Connection {
    commands: mpsc::Sender<Command>,
    events: mpsc::Receiver<Event>,
    cancel: CancellationToken,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn event(events: &mpsc::Sender<Event>, ctx: &egui::Context, event: Event) -> Result<()> {
    events.send(event).await.context("远控窗口已关闭")?;
    ctx.request_repaint();
    Ok(())
}

async fn drive(
    store: &Store,
    device: &str,
    ctx: &egui::Context,
    events: &mpsc::Sender<Event>,
    mut commands: mpsc::Receiver<Command>,
) -> Result<()> {
    let result = tokio::time::timeout(
        Duration::from_secs(22),
        client::open(store, device, Request::Screen { version: VERSION }),
    )
    .await
    .context("远控连接超时")?;
    let (socket, hello) = match result {
        Err(error) if error.to_string() == DESKTOP_SWITCHED => return Err(DesktopSwitched.into()),
        result => result?,
    };
    let display: Display = serde_json::from_value(hello["display"].clone())?;
    let backend = hello["capture"].as_str().unwrap_or("").to_owned();
    let locked = hello["locked"].as_bool().unwrap_or(false);
    let clipboard_text = hello["clipboard_text"].as_bool().unwrap_or(false);
    let frame_flow = hello["frame_flow"].as_bool().unwrap_or(false);
    event(
        events,
        ctx,
        Event::Connected {
            display,
            backend,
            locked,
            clipboard_text,
            frame_flow,
        },
    )
    .await?;
    let (mut reader, mut writer) = tokio::io::split(socket);
    let read = async {
        loop {
            let incoming = match protocol::read_json::<_, Header>(&mut reader).await? {
                Header::Frame { frame } => {
                    frame.validate()?;
                    let mut bytes = vec![0; frame.bytes];
                    let started = Instant::now();
                    reader.read_exact(&mut bytes).await?;
                    let wire = started.elapsed().as_secs_f32() * 1000.0;
                    let (decoded, timing) = tokio::task::spawn_blocking(move || {
                        let started = Instant::now();
                        let mut timing = Timing {
                            capture: frame.capture_ms,
                            encode: frame.encode_ms,
                            wire,
                            decode: 0.0,
                        };
                        let decoded = frame.decode(&bytes)?;
                        timing.decode = started.elapsed().as_secs_f32() * 1000.0;
                        Ok::<_, anyhow::Error>((decoded, timing))
                    })
                    .await??;
                    Event::Frame(decoded, timing)
                }
                Header::Display { display } => Event::Display(display),
                Header::Cursor { at } => Event::Cursor(at),
                Header::Notice { message, error } => Event::Notice { message, error },
                Header::DesktopSwitched => return Err(DesktopSwitched.into()),
                Header::Closed { reason } => bail!("{reason}"),
            };
            event(events, ctx, incoming).await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let latency_probe = async {
        loop {
            // 独立小请求经过同一条加密链路，可以区分网络等待和画面处理时间。
            let started = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                client::remote(store, device, Request::Ping),
            )
            .await;
            let latency = if matches!(result, Ok(Ok(_))) {
                started.elapsed().as_secs_f32() * 1000.0
            } else {
                2000.0
            };
            event(events, ctx, Event::LinkLatency(latency)).await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let write = async {
        while let Some(mut pending) = commands.recv().await {
            // 链路暂时繁忙时跳过旧坐标，离散输入和帧请求仍保持先后顺序。
            for _ in 0..63 {
                let Ok(next) = commands.try_recv() else { break };
                if !pending.is_motion() || !next.is_motion() {
                    protocol::write_json(&mut writer, &pending).await?;
                }
                pending = next;
            }
            protocol::write_json(&mut writer, &pending).await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::pin!(read);
    let result = tokio::select! {
        biased;
        result = &mut read => result,
        result = write => {
            if result.is_err() {
                // 桌面切换时写端可能先收到断开，给读端时间取到切换通知。
                tokio::time::timeout(Duration::from_millis(450), &mut read).await.unwrap_or(result)
            } else {
                result
            }
        },
        result = latency_probe => result,
    };
    result.map_err(|error| {
        if error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
            matches!(
                cause.kind(),
                ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset
                    | ErrorKind::UnexpectedEof
            ) || matches!(cause.raw_os_error(), Some(109 | 232 | 233))
        }) {
            DesktopSwitched.into()
        } else {
            error
        }
    })
}

struct Viewer {
    store: Store,
    device: String,
    name: String,
    runtime: tokio::runtime::Runtime,
    connection: Option<Connection>,
    display: Option<Display>,
    texture: Option<egui::TextureHandle>,
    size: Option<Size>,
    quality: Quality,
    cursor: Option<Point>,
    notice: String,
    notice_error: bool,
    backend: String,
    locked: bool,
    clipboard_text: bool,
    remote_ime: bool,
    retry_at: Option<Instant>,
    retries: u8,
    fullscreen: bool,
    input: InputState,
    rate_at: Instant,
    rate_frames: u32,
    rate_bytes: usize,
    stats: String,
    flow: Option<FlowControl>,
    timing: Timing,
    link_ms: Option<f32>,
}

impl Viewer {
    fn new(store: Store, device: String, name: String, ctx: &egui::Context) -> Result<Self> {
        let mut viewer = Self {
            store,
            device,
            name,
            runtime: crate::runtime()?,
            connection: None,
            display: None,
            texture: None,
            size: None,
            quality: Quality::Balanced,
            cursor: None,
            notice: String::new(),
            notice_error: false,
            backend: String::new(),
            locked: false,
            clipboard_text: false,
            remote_ime: true,
            retry_at: None,
            retries: 0,
            fullscreen: false,
            input: InputState::default(),
            rate_at: Instant::now(),
            rate_frames: 0,
            rate_bytes: 0,
            stats: String::new(),
            flow: None,
            timing: Timing::default(),
            link_ms: None,
        };
        viewer.connect(ctx);
        Ok(viewer)
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.retry_at = None;
        self.display = None;
        self.size = None;
        self.texture = None;
        self.cursor = None;
        self.input = InputState::default();
        self.notice.clear();
        self.backend.clear();
        self.locked = false;
        self.clipboard_text = false;
        self.stats.clear();
        self.flow = None;
        self.timing = Timing::default();
        self.link_ms = None;
        self.rate_at = Instant::now();
        self.rate_frames = 0;
        self.rate_bytes = 0;
        let (commands, rx) = mpsc::channel(256);
        let (tx, events) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let store = self.store.clone();
        let device = self.device.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(async move {
            tokio::select! {
                _ = worker_cancel.cancelled() => {}
                result = drive(&store, &device, &ctx, &tx, rx) => {
                    let change = match result {
                        Err(error) if error.is::<DesktopSwitched>() => Event::Switching,
                        Err(error) => Event::Ended(format!("{error:#}")),
                        Ok(()) => Event::Ended("远控会话已结束".into()),
                    };
                    let _ = event(&tx, &ctx, change).await;
                }
            }
        });
        self.connection = Some(Connection {
            commands,
            events,
            cancel,
        });
    }

    fn end(&mut self, reason: String) {
        self.connection = None;
        self.display = None;
        self.texture = None;
        self.size = None;
        self.input = InputState::default();
        self.retry_at = None;
        self.retries = 0;
        self.notice = reason;
        self.notice_error = true;
    }

    fn send(&mut self, command: Command) {
        if let Some(connection) = &self.connection
            && let Err(error) = connection.commands.try_send(command)
            && !matches!(&error, mpsc::error::TrySendError::Full(command) if command.is_motion())
        {
            self.end("远控连接中断或输入队列已满，请重新连接。".into());
        }
    }

    fn frame(&mut self, decoded: Decoded, ctx: &egui::Context) -> Result<()> {
        if !decoded.full {
            ensure!(
                self.size == Some(decoded.size) && self.texture.is_some(),
                "未收到更新块对应的完整画面"
            );
        }
        for patch in decoded.patches {
            let image = egui::ColorImage::from_gray(patch.size, &patch.pixels);
            if let Some(texture) = self.texture.as_mut() {
                if decoded.full {
                    texture.set(image, egui::TextureOptions::LINEAR);
                } else {
                    texture.set_partial(patch.at, image, egui::TextureOptions::LINEAR);
                }
            } else {
                self.texture =
                    Some(ctx.load_texture("remote-screen", image, egui::TextureOptions::LINEAR));
            }
        }
        self.size = Some(decoded.size);
        self.rate_frames += 1;
        self.rate_bytes += decoded.bytes;
        Ok(())
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Some(incoming) = self
            .connection
            .as_mut()
            .and_then(|c| c.events.try_recv().ok())
        {
            match incoming {
                Event::Connected {
                    display,
                    backend,
                    locked,
                    clipboard_text,
                    frame_flow,
                } => {
                    self.display = Some(display);
                    self.backend = backend;
                    self.locked = locked;
                    self.clipboard_text = clipboard_text;
                    self.send(Command::Quality {
                        quality: self.quality,
                    });
                    self.flow = frame_flow.then(FlowControl::default);
                    self.send(
                        self.flow
                            .as_ref()
                            .map_or(Command::Next, FlowControl::command),
                    );
                }
                Event::Frame(decoded, timing) => {
                    let bytes = decoded.bytes;
                    if let Err(error) = self.frame(decoded, ctx) {
                        self.end(format!("{error:#}"));
                    } else {
                        self.retries = 0;
                        self.timing = timing;
                        if let Some(command) = self
                            .flow
                            .as_mut()
                            .and_then(|flow| flow.observe(bytes, timing.wire, self.link_ms))
                        {
                            self.send(command);
                        }
                        self.send(Command::Next);
                    }
                }
                Event::LinkLatency(ms) => self.link_ms = Some(ms),
                Event::Display(display) => {
                    self.display = Some(display);
                    self.texture = None;
                    self.size = None;
                    self.cursor = None;
                    self.input = InputState::default();
                    self.notice.clear();
                }
                Event::Cursor(at) => self.cursor = at,
                Event::Notice { message, error } => {
                    self.notice = message;
                    self.notice_error = error;
                }
                Event::Switching => self.switch_desktop(ctx),
                Event::Ended(reason)
                    if self.retries > 0
                        && (reason.contains("目标机已有远控会话")
                            || reason.contains("设备离线")) =>
                {
                    self.switch_desktop(ctx)
                }
                Event::Ended(reason) => self.end(reason),
            }
        }
        let elapsed = self.rate_at.elapsed().as_secs_f64();
        if elapsed >= 2.0 {
            self.stats = format!(
                "{:.0} fps   {:.0} KiB/s",
                f64::from(self.rate_frames) / elapsed,
                self.rate_bytes as f64 / 1024.0 / elapsed
            );
            self.rate_at = Instant::now();
            self.rate_frames = 0;
            self.rate_bytes = 0;
        }
        if self.retry_at.is_some_and(|when| Instant::now() >= when) {
            self.connect(ctx);
        }
    }

    fn switch_desktop(&mut self, ctx: &egui::Context) {
        if self.retries >= 6 {
            self.end("Windows 桌面切换超时，请重连。".into());
            return;
        }
        self.connection = None;
        self.display = None;
        self.texture = None;
        self.size = None;
        self.input = InputState::default();
        self.notice.clear();
        self.retries += 1;
        // 让上一段远控先释放桌面资源，切换期间也不保留已失效的键鼠焦点。
        let delay = Duration::from_millis(420);
        self.retry_at = Some(Instant::now() + delay);
        ctx.request_repaint_after(delay);
    }

    fn toolbar(&mut self, ctx: &egui::Context) {
        let mut resolution = None;
        let previous = self.quality;
        let previous_ime = self.remote_ime;
        egui::TopBottomPanel::top("screen-toolbar")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(&self.name).size(20.0).strong());
                    ui.label(RichText::new("灰度远控").color(ACCENT));
                    ui.separator();
                    if let Some(display) = &self.display
                        && !self.locked
                    {
                        egui::ComboBox::from_id_salt("resolution")
                            .selected_text(format!("桌面 {}", display.size))
                            .width(164.0)
                            .show_ui(ui, |ui| {
                                for &size in &display.modes {
                                    if ui
                                        .selectable_label(size == display.size, size.to_string())
                                        .clicked()
                                        && size != display.size
                                    {
                                        resolution = Some(size);
                                    }
                                }
                            })
                            .response
                            .on_hover_text("切换目标机主屏的 Windows 分辨率，断开时恢复");
                    }
                    egui::ComboBox::from_id_salt("quality")
                        .selected_text(self.quality.label())
                        .width(105.0)
                        .show_ui(ui, |ui| {
                            for quality in [Quality::Low, Quality::Balanced, Quality::Sharp] {
                                ui.selectable_value(&mut self.quality, quality, quality.label());
                            }
                        })
                        .response
                        .on_hover_text("设置传输画质上限，链路拥塞时自动减小画面和流量");
                    egui::ComboBox::from_id_salt("screen-ime")
                        .selected_text(if self.remote_ime {
                            "输入法 · 远端"
                        } else {
                            "输入法 · 本机"
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.remote_ime, true, "输入法 · 远端");
                            ui.selectable_value(&mut self.remote_ime, false, "输入法 · 本机");
                        })
                        .response
                        .on_hover_text(
                            "远端模式可在画面内用 Shift 或 Ctrl+Shift 切换 Windows 输入法",
                        );
                    if ui
                        .button(if self.fullscreen {
                            "退出全屏"
                        } else {
                            "全屏"
                        })
                        .on_hover_text("F11")
                        .clicked()
                    {
                        self.toggle_fullscreen(ctx);
                    }
                    if self.connection.is_none() && self.retry_at.is_none() {
                        if ui.button("重新连接").clicked() {
                            self.connect(ctx);
                        }
                    } else if ui.button("断开").clicked() {
                        self.end("远控已断开".into());
                        self.notice_error = false;
                    }
                });
            });
        if self.quality != previous && self.display.is_some() {
            self.send(Command::Quality {
                quality: self.quality,
            });
        }
        if let Some(size) = resolution {
            self.send(Command::Resolution { size });
        }
        if previous_ime != self.remote_ime && self.input.active {
            self.input = InputState::default();
            if let Some(epoch) = self.display.as_ref().map(|d| d.epoch) {
                self.send(Command::Input {
                    epoch,
                    input: Input::Release,
                });
            }
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn status_bar(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("screen-status")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(18, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(size) = self.size {
                        ui.label(
                            RichText::new(format!("传输 {size}   {}", self.stats))
                                .color(TEXT_DIM)
                                .small(),
                        );
                        if !self.backend.is_empty() {
                            ui.label(RichText::new(&self.backend).color(TEXT_DIM).small());
                        }
                    }
                    if self.display.is_some() && let Some(ms) = self.link_ms {
                        let limited = self.flow.as_ref().is_some_and(FlowControl::limited);
                        let label = if ms >= 2000.0 { "链路 ≥2 s".into() } else { format!("链路 {ms:.0} ms") };
                        let timing = self.timing;
                        ui.label(RichText::new(if limited { format!("{label} · 省带宽") } else { label })
                            .color(if ms >= 180.0 { Color32::LIGHT_YELLOW } else { TEXT_DIM }).small())
                            .on_hover_text(format!("加密链路往返\n最近帧采集 {} ms · 编码 {} ms · 接收 {:.0} ms · 解码 {:.0} ms",
                                timing.capture.map_or("—".into(), |ms| format!("{ms:.0}")),
                                timing.encode.map_or("—".into(), |ms| format!("{ms:.0}")), timing.wire, timing.decode));
                    }
                    if !self.notice.is_empty() {
                        ui.label(
                            RichText::new(&self.notice)
                                .color(if self.notice_error {
                                    Color32::LIGHT_RED
                                } else {
                                    TEXT_DIM
                                })
                                .small(),
                        );
                    } else if self.size.is_some() {
                        ui.label(
                            RichText::new(if self.locked {
                                "Windows 锁屏 · 请在画面中手动解锁"
                            } else if self.input.active {
                                "键鼠已接入 · F11 全屏"
                            } else {
                                "点击画面开始键鼠操作"
                            })
                            .color(if self.input.active { ACCENT } else { TEXT_DIM })
                            .small(),
                        );
                    }
                });
            });
    }

    fn canvas(&mut self, ui: &mut egui::Ui) {
        if let (Some(texture), Some(size), Some(epoch)) = (
            &self.texture,
            self.size,
            self.display.as_ref().map(|d| d.epoch),
        ) {
            let avail = ui.available_rect_before_wrap();
            let native = Vec2::new(size.width as f32, size.height as f32);
            let scale = (avail.width() / native.x)
                .min(avail.height() / native.y)
                .max(0.0);
            let rect = Rect::from_center_size(avail.center(), native * scale);
            ui.allocate_rect(avail, egui::Sense::hover());
            ui.painter().image(
                texture.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            let actions = self.input.collect(ui.ctx(), rect, self.remote_ime);
            let interacting = self.input.active
                && ui.ctx().input(|i| {
                    i.pointer.hover_pos().is_some_and(|p| rect.contains(p))
                        || !self.input.buttons.is_empty()
                });
            // 本机光标立即响应，远端光标只在本机没有操作画面时绘制。
            if !interacting && let Some(at) = self.cursor {
                let point = rect.min
                    + rect.size() * Vec2::new(f32::from(at.x) / 65535.0, f32::from(at.y) / 65535.0);
                paint_cursor(&ui.painter().with_clip_rect(rect), point);
            }
            if !self.remote_ime && self.input.active {
                let anchor = self.cursor.map_or(rect.center(), |at| {
                    rect.min
                        + rect.size()
                            * Vec2::new(f32::from(at.x) / 65535.0, f32::from(at.y) / 65535.0)
                });
                let area = Rect::from_min_size(anchor, Vec2::splat(1.0));
                ui.output_mut(|output| {
                    output.ime = Some(egui::output::IMEOutput {
                        rect: area,
                        cursor_rect: area,
                    })
                });
            }
            for input in actions {
                if let Input::Paste { text } = &input {
                    let notice = if self.locked {
                        Some("解锁后可以粘贴剪贴板文本")
                    } else if text.len() > MAX_PASTE_BYTES || text.contains('\0') {
                        Some("剪贴板仅支持不含 NUL 的文本，单次最多 32 KiB")
                    } else if !self.clipboard_text {
                        Some("请更新目标机 WorkLink 以使用剪贴板粘贴")
                    } else {
                        None
                    };
                    if let Some(notice) = notice {
                        self.notice = notice.into();
                        self.notice_error = true;
                        continue;
                    }
                }
                self.send(Command::Input { epoch, input });
            }
        } else {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    if self.connection.is_some() || self.retry_at.is_some() {
                        ui.spinner();
                    }
                    ui.label(
                        RichText::new(if self.retry_at.is_some() {
                            "正在切换 Windows 桌面"
                        } else if self.display.is_some() {
                            "正在接收画面"
                        } else if self.connection.is_some() {
                            "正在连接远控桌面"
                        } else {
                            "远控未连接"
                        })
                        .size(22.0)
                        .strong(),
                    );
                });
            });
        }
    }
}

impl eframe::App for Viewer {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        if ctx.input(|i| i.key_pressed(Key::F11)) {
            self.toggle_fullscreen(ctx);
        }
        self.toolbar(ctx);
        self.status_bar(ctx);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(SURFACE))
            .show(ctx, |ui| self.canvas(ui));
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

fn paint_cursor(painter: &egui::Painter, origin: Pos2) {
    let points = [
        (0.0, 0.0),
        (0.0, 15.0),
        (4.8, 11.0),
        (8.0, 17.0),
        (10.0, 16.0),
        (7.0, 10.0),
        (12.5, 10.0),
    ];
    painter.add(egui::Shape::Path(egui::epaint::PathShape {
        points: points
            .into_iter()
            .map(|(x, y)| origin + Vec2::new(x, y))
            .collect(),
        closed: true,
        fill: Color32::WHITE,
        stroke: Stroke::new(1.3_f32, Color32::BLACK).into(),
    }));
}

#[derive(Default)]
struct InputState {
    active: bool,
    buttons: Vec<Button>,
    keys: BTreeSet<u16>,
    mods: [bool; 3],
    last: Option<Point>,
    composing: bool,
}

impl InputState {
    fn release(&mut self, out: &mut Vec<Input>) {
        if self.active {
            out.push(Input::Release);
        }
        *self = Self::default();
    }

    fn modifiers(&mut self, mods: Modifiers, out: &mut Vec<Input>) {
        for (idx, (vk, down)) in [(0x11, mods.ctrl), (0x10, mods.shift), (0x12, mods.alt)]
            .into_iter()
            .enumerate()
        {
            if self.mods[idx] != down {
                out.push(Input::Key { vk, down });
                self.mods[idx] = down;
            }
        }
    }

    fn collect(&mut self, ctx: &egui::Context, rect: Rect, remote_ime: bool) -> Vec<Input> {
        let mut output = Vec::new();
        let (focused, events, modifiers) =
            ctx.input(|i| (i.focused, i.events.clone(), i.modifiers));
        if !focused || rect.width() < 1.0 || rect.height() < 1.0 {
            self.release(&mut output);
            return output;
        }
        let mut moved = None;
        for event in events {
            if let egui::Event::PointerMoved(pos) = event {
                if self.active {
                    if rect.contains(pos) || !self.buttons.is_empty() {
                        moved = Some(normalize(pos, rect));
                    } else {
                        moved = None;
                    }
                }
                continue;
            }
            if let Some(at) = moved.take() {
                self.moved(at, &mut output);
            }
            match event {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    let button = match button {
                        egui::PointerButton::Primary => Button::Left,
                        egui::PointerButton::Secondary => Button::Right,
                        egui::PointerButton::Middle => Button::Middle,
                        egui::PointerButton::Extra1 => Button::Back,
                        egui::PointerButton::Extra2 => Button::Forward,
                    };
                    if pressed {
                        if !rect.contains(pos) {
                            self.release(&mut output);
                            continue;
                        }
                        self.active = true;
                        if !self.buttons.contains(&button) {
                            self.buttons.push(button);
                        }
                    } else if !self.buttons.contains(&button) {
                        continue;
                    } else {
                        self.buttons.retain(|&value| value != button);
                    }
                    self.modifiers(modifiers, &mut output);
                    let at = normalize(pos, rect);
                    self.last = Some(at);
                    output.push(Input::Button {
                        at,
                        button,
                        down: pressed,
                    });
                }
                _ if !self.active => {}
                egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                } => {
                    if let Some(pos) = ctx
                        .input(|i| i.pointer.hover_pos())
                        .filter(|p| rect.contains(*p))
                    {
                        self.modifiers(modifiers, &mut output);
                        let factor = match unit {
                            egui::MouseWheelUnit::Point => 3.0,
                            egui::MouseWheelUnit::Line => 120.0,
                            egui::MouseWheelUnit::Page => 360.0,
                        };
                        let scroll = |n: f32| (n * factor).round().clamp(-2400.0, 2400.0) as i16;
                        output.push(Input::Wheel {
                            at: normalize(pos, rect),
                            dx: scroll(delta.x),
                            dy: scroll(delta.y),
                        });
                    }
                }
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                    ..
                } if key != Key::F11 && (remote_ime || !self.composing) => {
                    self.modifiers(modifiers, &mut output);
                    let key = if remote_ime {
                        physical_key.unwrap_or(key)
                    } else {
                        key
                    };
                    if let Some((vk, printable)) = key_code(key)
                        && (printable
                            && (remote_ime
                                || modifiers.ctrl
                                || modifiers.alt
                                || self.keys.contains(&vk))
                            || !printable)
                    {
                        if pressed {
                            self.keys.insert(vk);
                            output.push(Input::Key { vk, down: true });
                        } else if self.keys.remove(&vk) {
                            output.push(Input::Key { vk, down: false });
                        }
                    }
                }
                egui::Event::Paste(text) if !text.is_empty() => output.push(Input::Paste { text }),
                egui::Event::Ime(egui::ImeEvent::Preedit(text)) if !remote_ime => {
                    self.composing = !text.is_empty();
                }
                egui::Event::Ime(egui::ImeEvent::Disabled) => self.composing = false,
                egui::Event::Ime(egui::ImeEvent::Commit(text)) if !remote_ime => {
                    self.composing = false;
                    output.extend(text_chunks(&text).map(|text| Input::Text { text: text.into() }));
                }
                egui::Event::Text(text) if !remote_ime && !self.composing => {
                    output.extend(text_chunks(&text).map(|text| Input::Text { text: text.into() }));
                }
                _ => {}
            }
        }
        if let Some(at) = moved {
            self.moved(at, &mut output);
        }
        if self.active {
            self.modifiers(modifiers, &mut output);
        }
        output
    }

    fn moved(&mut self, at: Point, out: &mut Vec<Input>) {
        if self.last != Some(at) {
            out.push(Input::Move { at });
            self.last = Some(at);
        }
    }
}

fn text_chunks(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut end = text.len().min(4096);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, rest) = text.split_at(end);
        text = rest;
        Some(chunk)
    })
}

fn normalize(pos: Pos2, rect: Rect) -> Point {
    // 映射画面内部而不是整个窗口，避免全屏留边或缩放时点错位置。
    let normalized = (pos - rect.min) / rect.size();
    Point {
        x: (normalized.x.clamp(0.0, 1.0) * 65535.0).round() as u16,
        y: (normalized.y.clamp(0.0, 1.0) * 65535.0).round() as u16,
    }
}

fn key_code(key: Key) -> Option<(u16, bool)> {
    let vk = match key {
        Key::ArrowDown => 0x28,
        Key::ArrowLeft => 0x25,
        Key::ArrowRight => 0x27,
        Key::ArrowUp => 0x26,
        Key::Escape => 0x1b,
        Key::Tab => 0x09,
        Key::Backspace => 0x08,
        Key::Enter => 0x0d,
        Key::Insert => 0x2d,
        Key::Delete => 0x2e,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F12 => 0x7b,
        Key::Space => return Some((0x20, true)),
        Key::Semicolon | Key::Colon => return Some((0xba, true)),
        Key::Equals | Key::Plus => return Some((0xbb, true)),
        Key::Comma => return Some((0xbc, true)),
        Key::Minus => return Some((0xbd, true)),
        Key::Period => return Some((0xbe, true)),
        Key::Slash | Key::Questionmark => return Some((0xbf, true)),
        Key::Backtick => return Some((0xc0, true)),
        Key::OpenBracket | Key::OpenCurlyBracket => return Some((0xdb, true)),
        Key::Backslash | Key::Pipe => return Some((0xdc, true)),
        Key::CloseBracket | Key::CloseCurlyBracket => return Some((0xdd, true)),
        Key::Quote => return Some((0xde, true)),
        _ => {
            let name = key.name().as_bytes();
            if let [ch] = name
                && ch.is_ascii_alphanumeric()
            {
                return Some((u16::from(ch.to_ascii_uppercase()), true));
            }
            return None;
        }
    };
    Some((vk, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pointer_mapping_ignores_letterboxing() {
        let rect = Rect::from_min_size(Pos2::new(160.0, 60.0), Vec2::new(640.0, 360.0));
        assert_eq!(normalize(rect.center(), rect), Point { x: 32768, y: 32768 });
        assert_eq!(normalize(Pos2::ZERO, rect), Point { x: 0, y: 0 });
        assert_eq!(normalize(rect.max, rect), Point { x: 65535, y: 65535 });
    }

    #[test]
    fn remote_ime_forwards_keys_without_local_text_and_preserves_paste() {
        let events = vec![
            egui::Event::Key {
                key: Key::A,
                physical_key: Some(Key::Q),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Text("a".into()),
            egui::Event::Paste("中文\n第二行".into()),
        ];
        let ctx = egui::Context::default();
        let mut input = InputState {
            active: true,
            ..Default::default()
        };
        let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
            let result = input.collect(ctx, Rect::from_min_size(Pos2::ZERO, Vec2::splat(400.0)), true);
            assert!(matches!(result.as_slice(), [Input::Key { vk: 0x51, down: true }, Input::Paste { text }] if text == "中文\n第二行"));
        });
    }
}
