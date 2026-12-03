mod capture;
mod codec;
mod host;
pub mod viewer;

use crate::{
    automation::session,
    config::{Store, find_peer},
    protocol,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

pub const VERSION: u8 = 1;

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
    let mut pipe = session::connect_helper(store, false).await?;
    protocol::write_json(
        &mut pipe,
        &session::SessionRequest::Screen {
            screen_peer: peer.into(),
        },
    )
    .await?;
    // 命名管道不支持半关闭，任意方向结束就释放两端，确保助手还原按键和显示模式。
    let (mut from_helper, mut to_helper) = tokio::io::split(pipe);
    let (mut from_peer, mut to_peer) = tokio::io::split(stream);
    tokio::select! {
        result = tokio::io::copy(&mut from_helper, &mut to_peer) => { result?; }
        result = tokio::io::copy(&mut from_peer, &mut to_helper) => { result?; }
    }
    Ok(())
}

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
        let scale = (width as f64 / desktop.width as f64)
            .min(height as f64 / desktop.height as f64)
            .min(1.0);
        Size {
            width: (desktop.width as f64 * scale).round().max(1.0) as u32,
            height: (desktop.height as f64 * scale).round().max(1.0) as u32,
        }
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
    Release,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Command {
    Next,
    Quality { quality: Quality },
    Resolution { size: Size },
    Input { epoch: u32, input: Input },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Header {
    Frame { frame: codec::Frame },
    Display { display: Display },
    Cursor { at: Option<Point> },
    Notice { message: String, error: bool },
    Closed { reason: String },
}
