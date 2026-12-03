mod broker;
mod capture;
mod codec;
mod flow;
mod host;
pub mod viewer;

use crate::{
    automation::session,
    config::{Store, find_peer},
    platform, protocol,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::Semaphore,
};

pub const VERSION: u8 = 1;
const MAX_PASTE_BYTES: usize = 32 * 1024;
const MIN_FRAME_BUDGET: u32 = 12 * 1024;
const MAX_FRAME_BUDGET: u32 = 128 * 1024;
const DESKTOP_SWITCHED: &str = "screen_desktop_switched";
const BROKER_NEEDED: &str = "screen_logon_desktop";

#[derive(Debug)]
struct DesktopSwitched;

impl std::fmt::Display for DesktopSwitched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(DESKTOP_SWITCHED)
    }
}

impl std::error::Error for DesktopSwitched {}

pub fn permitted(store: &Store, peer: &str) -> Result<()> {
    let cfg = store.read()?;
    ensure!(
        find_peer(&cfg, peer)?.allow.screen,
        "目标机还未授权远控，请在目标机的设备授权中启用「实时远控」"
    );
    Ok(())
}

pub async fn forward(
    store: &Store,
    peer: &str,
    version: u8,
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> Result<()> {
    ensure!(version == VERSION, "远控协议版本不兼容，请更新 WorkLink");
    permitted(store, peer)?;
    static SESSION: Semaphore = Semaphore::const_new(1);
    let _permit = SESSION.try_acquire().context("目标机已有远控会话")?;
    let owner = store.read()?.owner_sid;
    let session_id =
        platform::active_owner_session(&owner)?.context("目标机没有活动的 Windows 用户会话")?;
    let mut pipe = session::connect_helper(store, false).await?;
    protocol::write_json(
        &mut pipe,
        &session::SessionRequest::Screen {
            screen_peer: peer.into(),
        },
    )
    .await?;
    let hello = tokio::time::timeout(
        Duration::from_secs(16),
        protocol::read_json::<_, protocol::Reply>(&mut pipe),
    )
    .await??;
    // 锁屏背景仍由普通用户助手操作，只有 Winlogon 登录桌面需要服务助手。
    if hello.error.as_deref() == Some(BROKER_NEEDED) {
        drop(pipe);
        if !platform::session_locked(session_id)? {
            return Err(DesktopSwitched.into());
        }
        let (mut pipe, worker) = broker::start(session_id).await?;
        let result = bridge(store, peer, &mut pipe, stream).await;
        drop(pipe);
        worker.finish().await;
        result
    } else {
        protocol::write_json(stream, &hello).await?;
        if hello.ok {
            bridge(store, peer, &mut pipe, stream).await?;
        }
        Ok(())
    }
}

async fn bridge(
    store: &Store,
    peer: &str,
    pipe: &mut (impl AsyncRead + AsyncWrite + Unpin),
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> Result<()> {
    // 命名管道不支持半关闭，任意方向结束就释放两端，确保助手还原按键和显示模式。
    let (from_helper, mut to_helper) = tokio::io::split(pipe);
    let mut from_helper = BufReader::with_capacity(32 * 1024, from_helper);
    let (mut from_peer, mut to_peer) = tokio::io::split(stream);
    let watch_permission = async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            permitted(store, peer)?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = tokio::io::copy_buf(&mut from_helper, &mut to_peer) => { result?; }
        result = tokio::io::copy(&mut from_peer, &mut to_helper) => { result?; }
        result = watch_permission => { result?; }
    }
    Ok(())
}

pub use broker::run as run_worker;
pub use host::serve;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    fn area(self) -> usize {
        self.width as usize * self.height as usize
    }

    fn fit(self, width: u32, height: u32) -> Self {
        let scale = (width as f64 / self.width as f64)
            .min(height as f64 / self.height as f64)
            .min(1.0);
        Self {
            width: (self.width as f64 * scale).round().max(1.0) as u32,
            height: (self.height as f64 * scale).round().max(1.0) as u32,
        }
    }
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} × {}", self.width, self.height)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Quality {
    Low,
    #[default]
    Balanced,
    Sharp,
}

impl Quality {
    fn dimensions(self, desktop: Size) -> Size {
        let (width, height) = match self {
            Self::Low => (960, 540),
            Self::Balanced => (1280, 720),
            Self::Sharp => (1920, 1080),
        };
        desktop.fit(width, height)
    }

    fn interval(self) -> std::time::Duration {
        std::time::Duration::from_millis(match self {
            Self::Low => 55,
            Self::Balanced => 42,
            Self::Sharp => 33,
        })
    }

    fn jpeg_quality(self) -> u8 {
        match self {
            Self::Low => 64,
            Self::Balanced => 76,
            Self::Sharp => 85,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Low => "省流 · 540p",
            Self::Balanced => "均衡 · 720p",
            Self::Sharp => "清晰 · 1080p",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Display {
    size: Size,
    modes: Vec<Size>,
    epoch: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Point {
    x: u16,
    y: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Input {
    Move {
        at: Point,
    },
    Button {
        at: Point,
        button: Button,
        down: bool,
    },
    Wheel {
        at: Point,
        dx: i16,
        dy: i16,
    },
    Key {
        vk: u16,
        down: bool,
    },
    Text {
        text: String,
    },
    Paste {
        text: String,
    },
    Release,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Command {
    Next,
    Flow { window: u8, budget: u32 },
    Quality { quality: Quality },
    Resolution { size: Size },
    Input { epoch: u32, input: Input },
}

impl Command {
    fn is_motion(&self) -> bool {
        matches!(
            self,
            Self::Input {
                input: Input::Move { .. },
                ..
            }
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Header {
    Frame { frame: codec::Frame },
    Display { display: Display },
    Cursor { at: Option<Point> },
    Notice { message: String, error: bool },
    DesktopSwitched,
    Closed { reason: String },
}
