use super::{
    Button, Command, DesktopSwitched, Header, Input, MAX_FRAME_BUDGET, MAX_PASTE_BYTES,
    MIN_FRAME_BUDGET, Point, Quality, Size,
    capture::{self, Capture, DesktopBinding, Monitor},
    codec,
};
use crate::{
    config::Store,
    protocol::{self, Reply},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    mem::size_of,
    sync::{Arc, mpsc as sync},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::windows::named_pipe::NamedPipeServer,
    sync::{Semaphore, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState},
    UI::Input::KeyboardAndMouse::*,
};

static SESSION: Semaphore = Semaphore::const_new(1);

struct Packet {
    header: Header,
    data: Vec<u8>,
}

struct Encoded {
    packet: Packet,
    pixels: Arc<Vec<u8>>,
}

struct PendingEncode {
    generation: u32,
    result: sync::Receiver<Result<Option<Encoded>>>,
}

struct FrameWindow {
    limit: u8,
    pending: u8,
    budget: u32,
}

impl From<Header> for Packet {
    fn from(header: Header) -> Self {
        Self {
            header,
            data: vec![],
        }
    }
}

pub async fn serve(
    store: &Store,
    peer: &str,
    mut pipe: NamedPipeServer,
    stop: CancellationToken,
) -> Result<()> {
    let permit = match super::permitted(store, peer)
        .and_then(|()| SESSION.try_acquire().context("目标机已有远控会话"))
    {
        Ok(permit) => permit,
        Err(error) => {
            protocol::write_json(&mut pipe, &Reply::error(error)).await?;
            return Ok(());
        }
    };
    let _permit = permit;
    run(pipe, false, stop).await
}

pub(super) async fn run(
    mut pipe: impl AsyncRead + AsyncWrite + Unpin,
    secure: bool,
    stop: CancellationToken,
) -> Result<()> {
    let (commands, receive) = sync::sync_channel(128);
    let (events, mut outgoing) = mpsc::channel(8);
    let (ready, hello) = oneshot::channel();
    let cancel = stop.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let worker_cancel = cancel.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let _dpi = capture::DpiGuard::enter();
        let worker = Worker::open(receive, events.clone(), secure);
        match worker {
            Ok(mut worker) => {
                let hello = worker.monitor.describe(worker.epoch).map(|display| {
                    serde_json::json!({"display": display, "capture": worker.capture.name(), "locked": worker.desktop.locked(), "clipboard_text": !worker.desktop.locked(), "frame_flow": true})
                });
                let reply = hello.map(Reply::ok).unwrap_or_else(Reply::error);
                let ok = reply.ok;
                if ready.send(reply).is_ok()
                    && ok
                    && let Err(error) = worker.run(&worker_cancel)
                {
                    let header = if error.is::<DesktopSwitched>() {
                        Header::DesktopSwitched
                    } else {
                        Header::Closed {
                            reason: format!("{error:#}"),
                        }
                    };
                    let _ = events.try_send(header.into());
                }
            }
            Err(error) => {
                let _ = ready.send(Reply::error(error));
            }
        }
    });
    let hello = tokio::time::timeout(Duration::from_secs(15), hello).await??;
    protocol::write_json(&mut pipe, &hello).await?;
    if !hello.ok {
        return Ok(());
    }
    let (mut reader, mut writer) = tokio::io::split(pipe);
    let read = async {
        loop {
            let command: Command = protocol::read_json(&mut reader).await?;
            // 队列满时结束会话，避免丢掉键盘或鼠标的释放事件。
            commands
                .try_send(command)
                .context("远控输入队列已满或会话已结束")?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let write = async {
        while let Some(packet) = outgoing.recv().await {
            protocol::write_packet(&mut writer, &packet.header, &packet.data).await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        result = read => result,
        result = write => result,
    };
    cancel.cancel();
    // 会话转移时先释放按键和显示模式，避免下一段捕获使用过期状态。
    drop(commands);
    drop(outgoing);
    worker.await?;
    result
}

struct Worker {
    input: Inject,
    capture: Capture,
    monitor: Monitor,
    quality: Quality,
    source: Size,
    target: Size,
    epoch: u32,
    previous: Option<Arc<Vec<u8>>>,
    encoding: Option<PendingEncode>,
    generation: u32,
    cursor: Option<Point>,
    credit: bool,
    window: Option<FrameWindow>,
    commands: sync::Receiver<Command>,
    outgoing: mpsc::Sender<Packet>,
    next_frame: Instant,
    capture_since: Instant,
    last_change: Instant,
    last_input_notice: Option<Instant>,
    desktop: DesktopBinding,
    _display_request: Option<DisplayRequest>,
}

struct DisplayRequest(bool);

impl DisplayRequest {
    fn new() -> Self {
        // Windows 可能已经关闭显示输出，远控锁屏时临时保持屏幕可用。
        Self(unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) } != 0)
    }
}

impl Drop for DisplayRequest {
    fn drop(&mut self) {
        if self.0 {
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}

impl Worker {
    fn open(
        commands: sync::Receiver<Command>,
        outgoing: mpsc::Sender<Packet>,
        secure: bool,
    ) -> Result<Self> {
        let desktop = DesktopBinding::open(secure)?;
        let display_request = desktop.locked().then(DisplayRequest::new);
        let monitor = Monitor::primary()?;
        let source = monitor.size()?;
        let quality = Quality::default();
        let target = quality.dimensions(source);
        let capture = Capture::open(&monitor, target)?;
        let now = Instant::now();
        Ok(Self {
            input: Inject {
                keys: BTreeSet::new(),
                buttons: Vec::new(),
            },
            monitor,
            capture,
            quality,
            source,
            target,
            epoch: 1,
            previous: None,
            encoding: None,
            generation: 0,
            cursor: None,
            credit: false,
            window: None,
            commands,
            outgoing,
            next_frame: now,
            capture_since: now,
            last_change: now,
            last_input_notice: None,
            desktop,
            _display_request: display_request,
        })
    }

    fn send(&self, header: Header) -> Result<()> {
        self.outgoing
            .try_send(header.into())
            .context("远控连接已关闭或接收端过慢")?;
        Ok(())
    }

    fn restart_capture(&mut self, source: Size) -> Result<()> {
        let reuse_capture = source == self.source && self.capture.name() == "DXGI";
        self.source = source;
        self.target = self.stream_size(source);
        // 调整画质只改变缩放后的尺寸，复用 DXGI 设备避免重新捕获时卡顿。
        if !reuse_capture {
            self.capture = Capture::compatible(self.target)?;
            self.capture = Capture::open(&self.monitor, self.target)?;
        }
        let now = Instant::now();
        self.previous = None;
        self.generation = self.generation.wrapping_add(1);
        self.capture_since = now;
        self.next_frame = now;
        self.last_change = now;
        Ok(())
    }

    fn stream_size(&self, source: Size) -> Size {
        let target = self.quality.dimensions(source);
        match self.window.as_ref().map(|flow| flow.budget) {
            Some(budget) if budget < 16 * 1024 => target.fit(640, 360),
            Some(budget) if budget < 25 * 1024 => target.fit(768, 432),
            Some(budget) if budget < 45 * 1024 => target.fit(960, 540),
            _ => target,
        }
    }

    fn can_send_frame(&self) -> bool {
        self.window
            .as_ref()
            .map_or(self.credit, |flow| flow.pending < flow.limit)
    }

    fn display_changed(&mut self, size: Size) -> Result<()> {
        self.input.release();
        self.restart_capture(size)?;
        self.epoch = self.epoch.wrapping_add(1);
        self.cursor = None;
        self.send(Header::Display {
            display: self.monitor.describe(self.epoch)?,
        })
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Next => {
                if let Some(flow) = &mut self.window {
                    flow.pending = flow.pending.saturating_sub(1);
                } else {
                    self.credit = true;
                }
            }
            Command::Flow { window, budget } => {
                let pending = self.window.as_ref().map_or(0, |flow| flow.pending);
                self.window = Some(FrameWindow {
                    limit: window.clamp(1, 2),
                    pending,
                    budget: budget.clamp(MIN_FRAME_BUDGET, MAX_FRAME_BUDGET),
                });
                // 预算降低时只缩小传输图像，桌面坐标和窗口布局保持稳定。
                if self.stream_size(self.source) != self.target {
                    self.desktop.check()?;
                    self.restart_capture(self.source)?;
                }
            }
            Command::Quality { quality } if self.quality != quality => {
                self.desktop.check()?;
                self.quality = quality;
                self.restart_capture(self.source)?;
            }
            Command::Quality { .. } => {}
            Command::Resolution { size } => {
                self.desktop.check()?;
                if self.desktop.locked() {
                    return self.send(Header::Notice {
                        message: "解锁后可以调整桌面分辨率".into(),
                        error: true,
                    });
                }
                match self.monitor.resize(size) {
                    Ok(()) => self.display_changed(self.monitor.size()?)?,
                    Err(error) => self.send(Header::Notice {
                        message: format!("{error:#}"),
                        error: true,
                    })?,
                }
            }
            Command::Input { epoch, input } if epoch == self.epoch => {
                self.desktop.check()?;
                if !self.desktop.can_input() {
                    return Err(DesktopSwitched.into());
                }
                if self.desktop.locked() && matches!(input, Input::Paste { .. }) {
                    return self.input_notice("解锁后可以粘贴剪贴板文本".into());
                }
                if let Err(error) = self.input.apply(input) {
                    return self.input_notice(format!("{error:#}"));
                }
                // 操作后尽快取新画面，避免静止阶段的低频轮询拖慢反馈。
                self.last_change = Instant::now();
                self.next_frame = self
                    .next_frame
                    .min(Instant::now() + Duration::from_millis(12));
            }
            Command::Input {
                input: Input::Release,
                ..
            } => self.input.release(),
            Command::Input { .. } => {}
        }
        Ok(())
    }

    fn input_notice(&mut self, message: String) -> Result<()> {
        // 拒绝按键时仍保留画面，高频移动也只需要一条状态提示。
        if self
            .last_input_notice
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
        {
            self.last_input_notice = Some(Instant::now());
            self.send(Header::Notice {
                message,
                error: true,
            })?;
        }
        Ok(())
    }

    fn capture_frame(&mut self) -> Result<()> {
        self.desktop.check()?;
        let started = Instant::now();
        let mut result = self
            .capture
            .frame(self.source, self.target, self.previous.is_none());
        let first_frame_stalled = matches!(&result, Ok(None))
            && self.previous.is_none()
            && self.capture_since.elapsed() >= Duration::from_millis(300);
        if self.capture.name() == "DXGI" && result.is_err() {
            self.desktop.check()?;
            self.capture = Capture::compatible(self.target)?;
            self.send(Header::Notice {
                message: "当前显示驱动使用兼容捕获".into(),
                error: false,
            })?;
            result = self.capture.frame(self.source, self.target, true);
        } else if self.capture.name() == "DXGI" && first_frame_stalled {
            // 静止桌面可能没有新 DXGI 帧，用一次兼容截图初始化画面，后续仍等 DXGI 更新。
            self.desktop.check()?;
            result = Capture::compatible(self.target)?.frame(self.source, self.target, true);
        }
        let pixels = match result {
            Ok(Some(pixels)) => pixels,
            Ok(None) => return Ok(()),
            Err(error) => {
                self.desktop.check()?;
                // 登录动画切换时绘制可能先失败，等 Windows 报出新的桌面再交接。
                if self.desktop.locked() && self.last_change.elapsed() < Duration::from_millis(900)
                {
                    return Ok(());
                }
                return Err(error);
            }
        };
        let pixels = Arc::new(pixels);
        let baseline = self.previous.clone();
        let size = self.target;
        let quality = self.quality;
        let budget = self.window.as_ref().map(|flow| flow.budget);
        let capture_ms = started.elapsed().as_secs_f32() * 1000.0;
        let (send, result) = sync::sync_channel(1);
        // 大帧压缩时保持采集线程可处理键鼠；始终只允许一帧进入编码。
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let encoded = codec::encode(
                size,
                &pixels,
                baseline.as_deref().map(Vec::as_slice),
                quality,
                budget,
            )
            .map(|result| {
                result.map(|(mut frame, data)| {
                    frame.capture_ms = Some(capture_ms);
                    frame.encode_ms = Some(started.elapsed().as_secs_f32() * 1000.0);
                    Encoded {
                        packet: Packet {
                            header: Header::Frame { frame },
                            data,
                        },
                        pixels,
                    }
                })
            });
            let _ = send.send(encoded);
        });
        self.encoding = Some(PendingEncode {
            generation: self.generation,
            result,
        });
        Ok(())
    }

    fn publish_frame(&mut self) -> Result<()> {
        let Some(pending) = &self.encoding else {
            return Ok(());
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(sync::TryRecvError::Empty) => return Ok(()),
            Err(sync::TryRecvError::Disconnected) => anyhow::bail!("远控编码任务已结束"),
        };
        let generation = pending.generation;
        self.encoding = None;
        if generation == self.generation
            && self.can_send_frame()
            && let Some(encoded) = result?
        {
            // 只以已经发出的画面为基准，带宽不足时跳过采样也不会遗漏更新。
            self.desktop.check()?;
            self.outgoing
                .try_send(encoded.packet)
                .context("远控连接已关闭或接收端过慢")?;
            self.previous = Some(encoded.pixels);
            self.last_change = Instant::now();
            self.credit = false;
            if let Some(flow) = &mut self.window {
                flow.pending += 1;
            }
        }
        Ok(())
    }

    fn run(&mut self, cancel: &CancellationToken) -> Result<()> {
        let mut next_display = Instant::now();
        let mut next_cursor = Instant::now();
        while !cancel.is_cancelled() {
            let now = Instant::now();
            self.publish_frame()?;
            if now >= next_display {
                self.desktop.check()?;
                if !self.desktop.can_input() {
                    return Err(DesktopSwitched.into());
                }
                let size = self.monitor.size()?;
                if size != self.source {
                    self.display_changed(size)?;
                }
                next_display = now + Duration::from_millis(500);
            }
            if now >= next_cursor {
                let at = self.monitor.cursor(self.source);
                if at != self.cursor && self.outgoing.capacity() > 3 {
                    self.send(Header::Cursor { at })?;
                    self.cursor = at;
                }
                next_cursor = now + Duration::from_millis(40);
            }
            if self.can_send_frame() && self.encoding.is_none() && now >= self.next_frame {
                self.capture_frame()?;
                let interval = if self.last_change.elapsed() < Duration::from_millis(500) {
                    self.quality.interval()
                } else {
                    Duration::from_millis(150)
                };
                self.next_frame = now + interval;
            }
            let deadline = if self.encoding.is_some() {
                next_cursor.min(now + Duration::from_millis(4))
            } else if self.can_send_frame() {
                next_cursor.min(self.next_frame)
            } else {
                next_cursor
            };
            let command = match self
                .commands
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(command) => command,
                Err(sync::RecvTimeoutError::Timeout) => continue,
                Err(sync::RecvTimeoutError::Disconnected) => break,
            };
            let mut pending = command;
            // 采集期间到达的旧坐标无需逐个重放，按下和释放仍按原顺序送达。
            for _ in 0..31 {
                let Ok(next) = self.commands.try_recv() else {
                    break;
                };
                if !pending.is_motion() || !next.is_motion() {
                    self.command(pending)?;
                }
                pending = next;
            }
            self.command(pending)?;
        }
        Ok(())
    }
}

struct Inject {
    keys: BTreeSet<u16>,
    buttons: Vec<Button>,
}

impl Inject {
    fn apply(&mut self, input: Input) -> Result<()> {
        match input {
            Input::Move { at } => position(at)?,
            Input::Button { at, button, down } => {
                let (flags, data) = button_event(button, down);
                submit(&[absolute_mouse(at, flags, data)])?;
                if down && !self.buttons.contains(&button) {
                    self.buttons.push(button);
                } else if !down {
                    self.buttons.retain(|&value| value != button);
                }
            }
            Input::Wheel { at, dx, dy } => {
                position(at)?;
                if dy != 0 {
                    mouse(MOUSEEVENTF_WHEEL, i32::from(dy) as u32)?;
                }
                if dx != 0 {
                    mouse(MOUSEEVENTF_HWHEEL, i32::from(dx) as u32)?;
                }
            }
            Input::Key { vk, down } => {
                ensure!((8..=254).contains(&vk), "按键代码无效");
                virtual_key(vk, down)?;
                if down {
                    self.keys.insert(vk);
                } else {
                    self.keys.remove(&vk);
                }
            }
            Input::Text { text } => {
                ensure!(text.len() <= 4096, "输入文本过长");
                let inputs: Vec<_> = text
                    .encode_utf16()
                    .flat_map(|c| {
                        [
                            keyboard(0, c, KEYEVENTF_UNICODE),
                            keyboard(0, c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                        ]
                    })
                    .collect();
                submit(&inputs)?;
            }
            Input::Paste { text } => self.paste(text)?,
            Input::Release => self.release(),
        }
        Ok(())
    }

    fn paste(&self, text: String) -> Result<()> {
        ensure!(
            !text.is_empty() && text.len() <= MAX_PASTE_BYTES && !text.contains('\0'),
            "剪贴板文本超长或包含 NUL"
        );
        let mut clipboard = arboard::Clipboard::new().context("无法打开远端剪贴板")?;
        clipboard.set_text(text).context("无法写入远端剪贴板")?;
        // 用目标应用自己的粘贴功能保留换行和 Unicode，也兼容正在使用的远端输入法。
        let held = self.keys.contains(&VK_CONTROL);
        let mut keys = Vec::with_capacity(4);
        if !held {
            keys.push(keyboard(VK_CONTROL, 0, 0));
        }
        keys.extend([keyboard(0x56, 0, 0), keyboard(0x56, 0, KEYEVENTF_KEYUP)]);
        if !held {
            keys.push(keyboard(VK_CONTROL, 0, KEYEVENTF_KEYUP));
        }
        submit(&keys)
    }

    fn release(&mut self) {
        // 失焦或链路断开也要释放按下的组合键，避免远端一直保持 Ctrl 或拖动状态。
        for vk in std::mem::take(&mut self.keys) {
            let _ = virtual_key(vk, false);
        }
        for button in self.buttons.drain(..) {
            let (flags, data) = button_event(button, false);
            let _ = mouse(flags, data);
        }
    }
}

impl Drop for Inject {
    fn drop(&mut self) {
        self.release();
    }
}

fn position(at: Point) -> Result<()> {
    submit(&[absolute_mouse(at, 0, 0)])
}

fn absolute_mouse(at: Point, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    // 输入队列的绝对坐标按主屏归一化，与高 DPI 下的逻辑像素无关。
    mouse_input(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | flags,
        data,
        i32::from(at.x),
        i32::from(at.y),
    )
}

fn submit(inputs: &[INPUT]) -> Result<()> {
    if !inputs.is_empty() {
        let submitted = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        if submitted as usize != inputs.len() {
            let error = std::io::Error::last_os_error();
            anyhow::bail!(
                "Windows 拒绝了远控键鼠输入（{}）",
                error.raw_os_error().unwrap_or_default()
            );
        }
    }
    Ok(())
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn virtual_key(vk: u16, down: bool) -> Result<()> {
    let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
    // 扫描码让 Windows 输入法按目标机布局处理按键，也兼容锁屏输入。
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
    if scan & 0xff != 0 && scan >> 8 != 0xe1 {
        flags |= KEYEVENTF_SCANCODE;
        if scan >> 8 == 0xe0 {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        return submit(&[keyboard(0, (scan & 0xff) as u16, flags)]);
    }
    if matches!(
        vk,
        VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    ) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    submit(&[keyboard(vk, 0, flags)])
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: u32) -> Result<()> {
    submit(&[mouse_input(flags, data, 0, 0)])
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: u32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                mouseData: data,
                dx,
                dy,
                ..Default::default()
            },
        },
    }
}

fn button_event(button: Button, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match (button, down) {
        (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (Button::Back, true) => (MOUSEEVENTF_XDOWN, 1),
        (Button::Back, false) => (MOUSEEVENTF_XUP, 1),
        (Button::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
        (Button::Forward, false) => (MOUSEEVENTF_XUP, 2),
    }
}
