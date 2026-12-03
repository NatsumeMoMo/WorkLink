use super::{BROKER_NEEDED, DesktopSwitched, Display, Point, Size};
use crate::platform::{self, Handle, wincheck};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows::{
    Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
        Direct3D11::*,
        Dxgi::{Common::DXGI_MODE_ROTATION_IDENTITY, *},
    },
    core::Interface,
};
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::{StationsAndDesktops::*, Threading::*},
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

pub(super) struct DpiGuard(DPI_AWARENESS_CONTEXT);

impl DpiGuard {
    pub fn enter() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for DpiGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

struct InputDesktop(HDESK);

impl InputDesktop {
    fn open(access: u32) -> Result<Self> {
        let handle = unsafe { OpenInputDesktop(0, 0, access) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("当前 Windows 桌面不可访问");
        }
        Ok(Self(handle))
    }

    fn name(&self) -> Result<String> {
        desktop_name(self.0)
    }
}

fn desktop_name(desktop: HDESK) -> Result<String> {
    let mut name = [0u16; 64];
    let mut needed = 0;
    wincheck(unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of::<[u16; 64]>() as u32,
            &mut needed,
        )
    })?;
    Ok(wide_text(&name))
}

impl Drop for InputDesktop {
    fn drop(&mut self) {
        unsafe { CloseDesktop(self.0) };
    }
}

pub(super) struct DesktopBinding {
    name: String,
    locked: bool,
}

impl DesktopBinding {
    pub fn open(secure: bool) -> Result<Self> {
        let locked = platform::session_locked(u32::MAX)?;
        let name = if secure { "Winlogon" } else { "Default" };
        let current = Self::desktop(locked).and_then(|desktop| desktop.name());
        if secure
            && (!locked
                || current
                    .as_ref()
                    .is_ok_and(|active| !active.eq_ignore_ascii_case(name)))
        {
            return Err(DesktopSwitched.into());
        }
        if !secure
            && locked
            && (!current
                .as_ref()
                .is_ok_and(|active| active.eq_ignore_ascii_case(name))
                || !lock_ui_has_focus())
        {
            anyhow::bail!(BROKER_NEEDED);
        }
        ensure!(
            current?.eq_ignore_ascii_case(name),
            "当前 Windows 安全桌面暂不可访问"
        );
        // Windows 登录组件切换桌面时，助手的输入仍须来自进程启动时所在的桌面。
        let own = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        ensure!(
            !own.is_null() && desktop_name(own)?.eq_ignore_ascii_case(name),
            "远控助手不在目标输入桌面"
        );
        Ok(Self {
            name: name.to_owned(),
            locked,
        })
    }

    fn desktop(locked: bool) -> Result<InputDesktop> {
        if platform::session_locked(u32::MAX)? != locked {
            return Err(DesktopSwitched.into());
        }
        InputDesktop::open(DESKTOP_READOBJECTS).or_else(|error| {
            if platform::session_locked(u32::MAX)? != locked {
                return Err(DesktopSwitched.into());
            }
            Err(error)
        })
    }

    pub fn check(&self) -> Result<()> {
        let current = match Self::desktop(self.locked) {
            Err(error) if self.locked && error.downcast_ref::<std::io::Error>().is_some() => {
                return Err(DesktopSwitched.into());
            }
            result => result?,
        };
        if !current.name()?.eq_ignore_ascii_case(&self.name) {
            return Err(DesktopSwitched.into());
        }
        Ok(())
    }

    pub fn can_input(&self) -> bool {
        !self.locked || self.name.eq_ignore_ascii_case("Winlogon") || lock_ui_has_focus()
    }

    pub fn locked(&self) -> bool {
        self.locked
    }
}

// 锁屏仍在 Default 时，避免把用户以为要输入给验证界面的内容发给其他窗口。
fn lock_ui_has_focus() -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.is_null() {
            // 待唤醒的锁屏可能没有焦点，允许用户点击唤起 Windows 登录框。
            return true;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(foreground, &mut pid);
        let process = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
        if process.0.is_null() {
            return false;
        }
        let mut path = [0u16; 512];
        let mut n = path.len() as u32;
        QueryFullProcessImageNameW(process.0, 0, path.as_mut_ptr(), &mut n) != 0
            && std::env::var("SystemRoot").is_ok_and(|root| {
                let path = wide_text(&path);
                path.eq_ignore_ascii_case(&format!(
                    "{root}\\SystemApps\\Microsoft.LockApp_cw5n1h2txyewy\\LockApp.exe"
                )) || path.eq_ignore_ascii_case(&format!("{root}\\System32\\LogonUI.exe"))
            })
    }
}

fn wide_text(text: &[u16]) -> String {
    let end = text.iter().position(|&v| v == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

fn dimensions(mode: &DEVMODEW) -> Size {
    Size {
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
    }
}

pub(super) struct Monitor {
    name: [u16; 32],
    original: DEVMODEW,
    applied: Option<DEVMODEW>,
}

impl Monitor {
    pub fn primary() -> Result<Self> {
        for index in 0..32 {
            let mut device = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if unsafe { EnumDisplayDevicesW(null(), index, &mut device, 0) } == 0 {
                break;
            }
            if device.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE == 0 {
                continue;
            }
            let original = Self::read_mode(&device.DeviceName, ENUM_CURRENT_SETTINGS)
                .context("无法读取主显示器的分辨率")?;
            return Ok(Self {
                name: device.DeviceName,
                original,
                applied: None,
            });
        }
        bail!("目标机没有可用的主显示器")
    }

    fn read_mode(name: &[u16], index: u32) -> Option<DEVMODEW> {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        (unsafe { EnumDisplaySettingsExW(name.as_ptr(), index, &mut mode, 0) } != 0).then_some(mode)
    }

    fn candidates(&self) -> impl Iterator<Item = DEVMODEW> + '_ {
        (0..4096)
            .map_while(|i| Self::read_mode(&self.name, i))
            .filter(|mode| {
                // 尺寸切换保留屏幕方向，避免改变其他应用的坐标系。
                mode.dmBitsPerPel == self.original.dmBitsPerPel
                    && unsafe {
                        mode.Anonymous1.Anonymous2.dmDisplayOrientation
                            == self.original.Anonymous1.Anonymous2.dmDisplayOrientation
                    }
                    && mode.dmPelsWidth >= 640
                    && mode.dmPelsHeight >= 480
            })
    }

    fn current(&self) -> Result<DEVMODEW> {
        Self::read_mode(&self.name, ENUM_CURRENT_SETTINGS).context("主显示器已断开")
    }

    pub fn size(&self) -> Result<Size> {
        let size = dimensions(&self.current()?);
        ensure!(size.width > 0 && size.height > 0, "主显示器的尺寸无效");
        Ok(size)
    }

    pub fn describe(&self, epoch: u32) -> Result<Display> {
        let size = self.size()?;
        let mut modes: Vec<_> = self.candidates().map(|m| dimensions(&m)).collect();
        modes.push(size);
        modes.sort_unstable_by_key(|s| (s.width, s.height));
        modes.dedup();
        modes.truncate(512);
        Ok(Display { size, modes, epoch })
    }

    pub fn resize(&mut self, size: Size) -> Result<()> {
        let current = self.current()?;
        if size == dimensions(&current) {
            return Ok(());
        }
        let mut mode = self
            .candidates()
            .filter(|m| dimensions(m) == size)
            .min_by_key(|m| m.dmDisplayFrequency.abs_diff(current.dmDisplayFrequency))
            .context("这台电脑的主显示器不支持所选分辨率")?;
        mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
        let test = unsafe {
            ChangeDisplaySettingsExW(self.name.as_ptr(), &mode, null_mut(), CDS_TEST, null())
        };
        ensure!(
            test == DISP_CHANGE_SUCCESSFUL,
            "Windows 拒绝所选分辨率（{test}）"
        );
        // 不写入注册表；会话断开时按原模式恢复。
        let result =
            unsafe { ChangeDisplaySettingsExW(self.name.as_ptr(), &mode, null_mut(), 0, null()) };
        ensure!(
            result == DISP_CHANGE_SUCCESSFUL,
            "无法调整目标机分辨率（{result}）"
        );
        if self.applied.is_none() {
            self.original = current;
        }
        self.applied = Some(Self::read_mode(&self.name, ENUM_CURRENT_SETTINGS).unwrap_or(mode));
        Ok(())
    }

    pub fn cursor(&self, size: Size) -> Option<Point> {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut info) } == 0 || info.flags & CURSOR_SHOWING == 0 {
            return None;
        }
        let (x, y) = (info.ptScreenPos.x, info.ptScreenPos.y);
        if x < 0 || y < 0 || x >= size.width as i32 || y >= size.height as i32 {
            return None;
        }
        Some(Point {
            x: (x as u32 * 65535 / size.width.saturating_sub(1).max(1)) as u16,
            y: (y as u32 * 65535 / size.height.saturating_sub(1).max(1)) as u16,
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(applied) = self.applied
            && let Ok(current) = self.current()
            && dimensions(&current) == dimensions(&applied)
            && current.dmDisplayFrequency == applied.dmDisplayFrequency
        {
            let mut original = self.original;
            original.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
            let result = unsafe {
                ChangeDisplaySettingsExW(self.name.as_ptr(), &original, null_mut(), 0, null())
            };
            if result != DISP_CHANGE_SUCCESSFUL {
                tracing::warn!(result, "remote screen: display restore failed");
            }
        }
    }
}

pub(super) enum Capture {
    Dxgi(Duplication),
    Gdi(GdiCapture),
}

impl Capture {
    pub fn open(monitor: &Monitor, output: Size) -> Result<Self> {
        match Duplication::open(&monitor.name) {
            Ok(capture) => Ok(Self::Dxgi(capture)),
            Err(error) => {
                tracing::debug!(%error, "remote screen: using GDI capture");
                Ok(Self::Gdi(GdiCapture::open(output)?))
            }
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Dxgi(_) => "DXGI",
            Self::Gdi(_) => "GDI",
        }
    }

    pub fn compatible(output: Size) -> Result<Self> {
        Ok(Self::Gdi(GdiCapture::open(output)?))
    }

    pub fn frame(&mut self, source: Size, output: Size, first: bool) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Dxgi(capture) => capture.frame(source, output, first),
            Self::Gdi(capture) => capture.frame(source, output).map(Some),
        }
    }
}

pub(super) struct Duplication {
    duplication: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    size: Size,
}

impl Duplication {
    fn open(name: &[u16]) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let name = wide_text(name);
            for i in 0..16 {
                let Ok(adapter) = factory.EnumAdapters1(i) else {
                    break;
                };
                for j in 0..32 {
                    let Ok(output) = adapter.EnumOutputs(j) else {
                        break;
                    };
                    let desc = output.GetDesc()?;
                    if wide_text(&desc.DeviceName) != name || !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    ensure!(
                        desc.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                        "旋转屏幕使用兼容捕获"
                    );
                    let (mut device, mut context) = (None, None);
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        Default::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;
                    let device = device.context("无法创建设备")?;
                    let context = context.context("无法创建捕获上下文")?;
                    let duplication = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
                    let mode = duplication.GetDesc().ModeDesc;
                    let size = Size {
                        width: mode.Width,
                        height: mode.Height,
                    };
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: size.width,
                        Height: size.height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: mode.Format,
                        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..Default::default()
                    };
                    let mut staging = None;
                    device.CreateTexture2D(&desc, None, Some(&mut staging))?;
                    return Ok(Self {
                        duplication,
                        context,
                        staging: staging.context("无法创建读取纹理")?,
                        size,
                    });
                }
            }
        }
        bail!("DXGI 未找到主屏输出")
    }

    fn frame(&mut self, source: Size, output: Size, first: bool) -> Result<Option<Vec<u8>>> {
        ensure!(source == self.size, "主屏分辨率已变化");
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        unsafe {
            match self
                .duplication
                .AcquireNextFrame(0, &mut info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            let captured = (|| {
                // 鼠标位置单独发送，移动鼠标不会触发纹理回读。
                if !first && info.LastPresentTime == 0 {
                    return Ok(None);
                }
                let texture: ID3D11Texture2D = resource.context("DXGI 帧为空")?.cast()?;
                self.context.CopyResource(&self.staging, &texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let bytes = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>(),
                    mapped.RowPitch as usize * source.height as usize,
                );
                let pixels = grayscale(bytes, mapped.RowPitch as usize, source, output);
                self.context.Unmap(&self.staging, 0);
                Ok(Some(pixels))
            })();
            let release = self.duplication.ReleaseFrame();
            captured.and_then(|frame| {
                release?;
                Ok(frame)
            })
        }
    }
}

pub(super) struct GdiCapture {
    source: HDC,
    target: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    data: *mut c_void,
}

impl GdiCapture {
    fn open(output: Size) -> Result<Self> {
        let mut capture = Self {
            source: null_mut(),
            target: null_mut(),
            bitmap: null_mut(),
            old: null_mut(),
            data: null_mut(),
        };
        unsafe {
            capture.source = GetDC(null_mut());
            ensure!(!capture.source.is_null(), "无法读取当前桌面");
            capture.target = CreateCompatibleDC(capture.source);
            ensure!(!capture.target.is_null(), "无法创建捕获缓冲");
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: output.width as i32,
                    biHeight: -(output.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            capture.bitmap = CreateDIBSection(
                capture.source,
                &bmi,
                DIB_RGB_COLORS,
                &mut capture.data,
                null_mut(),
                0,
            );
            ensure!(
                !capture.bitmap.is_null() && !capture.data.is_null(),
                "无法创建兼容捕获纹理"
            );
            capture.old = SelectObject(capture.target, capture.bitmap);
            ensure!(!capture.old.is_null(), "无法绑定捕获纹理");
            SetStretchBltMode(capture.target, HALFTONE);
        }
        Ok(capture)
    }

    fn frame(&mut self, source: Size, output: Size) -> Result<Vec<u8>> {
        unsafe {
            ensure!(
                StretchBlt(
                    self.target,
                    0,
                    0,
                    output.width as i32,
                    output.height as i32,
                    self.source,
                    0,
                    0,
                    source.width as i32,
                    source.height as i32,
                    SRCCOPY | CAPTUREBLT
                ) != 0,
                "无法捕获当前桌面"
            );
            GdiFlush();
            let bytes = std::slice::from_raw_parts(self.data.cast::<u8>(), output.area() * 4);
            Ok(grayscale(bytes, output.width as usize * 4, output, output))
        }
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_null() {
                SelectObject(self.target, self.old);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.target.is_null() {
                DeleteDC(self.target);
            }
            if !self.source.is_null() {
                ReleaseDC(null_mut(), self.source);
            }
        }
    }
}

fn luminance(bgra: &[u8]) -> u8 {
    ((29 * u32::from(bgra[0]) + 150 * u32::from(bgra[1]) + 77 * u32::from(bgra[2]) + 128) >> 8)
        as u8
}

fn grayscale(bytes: &[u8], stride: usize, source: Size, output: Size) -> Vec<u8> {
    let mut gray = Vec::with_capacity(output.area());
    if source == output {
        for y in 0..source.height as usize {
            let row = &bytes[y * stride..y * stride + source.width as usize * 4];
            gray.extend(row.as_chunks::<4>().0.iter().map(|pixel| luminance(pixel)));
        }
        return gray;
    }
    // 两轴各取两个采样点，缩小时细线更清楚，且不会为静止桌面分配大幅中间图。
    let xs: Vec<_> = (0..output.width)
        .map(|x| {
            let left = x * source.width / output.width;
            let right = ((x + 1) * source.width / output.width)
                .saturating_sub(1)
                .max(left);
            (left as usize * 4, right as usize * 4)
        })
        .collect();
    for y in 0..output.height {
        let top = y * source.height / output.height;
        let bottom = ((y + 1) * source.height / output.height)
            .saturating_sub(1)
            .max(top);
        let top = top as usize * stride;
        let bottom = bottom as usize * stride;
        for &(a, b) in &xs {
            let sum = u16::from(luminance(&bytes[top + a..]))
                + u16::from(luminance(&bytes[top + b..]))
                + u16::from(luminance(&bytes[bottom + a..]))
                + u16::from(luminance(&bytes[bottom + b..]));
            gray.push(((sum + 2) / 4) as u8);
        }
    }
    gray
}
