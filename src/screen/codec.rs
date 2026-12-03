use super::{Quality, Size};
use anyhow::{Result, ensure};
use image::{
    ColorType, ImageDecoder,
    codecs::jpeg::{JpegDecoder, JpegEncoder},
};
use serde::{Deserialize, Serialize};
use std::io::Cursor;

const TILE: u32 = 64;
pub(super) const MAX_PAYLOAD: usize = 2_200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Encoding {
    Deflate,
    Jpeg,
    Tiles,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Frame {
    pub size: Size,
    pub encoding: Encoding,
    pub bytes: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiles: Vec<u16>,
}

#[derive(Clone, Copy)]
struct Rect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

fn tile_rect(size: Size, id: usize) -> Rect {
    let cols = size.width.div_ceil(TILE);
    let x = (id as u32 % cols) * TILE;
    let y = (id as u32 / cols) * TILE;
    Rect {
        x: x as usize,
        y: y as usize,
        w: TILE.min(size.width - x) as usize,
        h: TILE.min(size.height - y) as usize,
    }
}

fn tile_count(size: Size) -> usize {
    (size.width.div_ceil(TILE) * size.height.div_ceil(TILE)) as usize
}

fn tile_rows(rect: Rect, stride: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    (rect.y..rect.y + rect.h).map(move |y| {
        let base = y * stride + rect.x;
        base..base + rect.w
    })
}

pub(super) fn encode(
    size: Size,
    pixels: &[u8],
    previous: Option<&[u8]>,
    quality: Quality,
) -> Result<Option<(Frame, Vec<u8>)>> {
    let stride = size.width as usize;
    let mut tiles = Vec::new();
    let mut changes = Vec::new();
    if let Some(previous) = previous {
        for id in 0..tile_count(size) {
            let rect = tile_rect(size, id);
            if tile_rows(rect, stride).any(|row| pixels[row.clone()] != previous[row]) {
                tiles.push(id as u16);
                for row in tile_rows(rect, stride) {
                    changes.extend_from_slice(&pixels[row]);
                }
            }
        }
        if tiles.is_empty() {
            return Ok(None);
        }
    }

    // 大面积滚动时用灰度 JPEG 降低突发流量；零散变化保持无损，细字不必反复损失精度。
    let full = previous.is_none() || changes.len() * 3 >= pixels.len() * 2;
    let (encoding, data) = if full {
        tiles.clear();
        let exact = miniz_oxide::deflate::compress_to_vec(pixels, 1);
        if exact.len() <= 110_000 {
            (Encoding::Deflate, exact)
        } else {
            let mut jpeg = Vec::new();
            JpegEncoder::new_with_quality(&mut jpeg, quality.jpeg_quality()).encode(
                pixels,
                size.width,
                size.height,
                ColorType::L8.into(),
            )?;
            if jpeg.len() < exact.len() {
                (Encoding::Jpeg, jpeg)
            } else {
                (Encoding::Deflate, exact)
            }
        }
    } else {
        (
            Encoding::Tiles,
            miniz_oxide::deflate::compress_to_vec(&changes, 1),
        )
    };
    ensure!(data.len() <= MAX_PAYLOAD, "远控帧过大");
    Ok(Some((
        Frame {
            size,
            encoding,
            bytes: data.len(),
            tiles,
        },
        data,
    )))
}

pub(super) struct Patch {
    pub at: [usize; 2],
    pub size: [usize; 2],
    pub pixels: Vec<u8>,
}

pub(super) struct Decoded {
    pub size: Size,
    pub full: bool,
    pub bytes: usize,
    pub patches: Vec<Patch>,
}

impl Frame {
    pub(super) fn validate(&self) -> Result<()> {
        let Size { width, height } = self.size;
        ensure!(
            (1..=1920).contains(&width) && (1..=1080).contains(&height),
            "远控帧尺寸无效"
        );
        ensure!((1..=MAX_PAYLOAD).contains(&self.bytes), "远控帧长度无效");
        if self.encoding == Encoding::Tiles {
            let count = tile_count(self.size);
            ensure!(
                !self.tiles.is_empty()
                    && self.tiles.len() <= count
                    && self.tiles.windows(2).all(|p| p[0] < p[1])
                    && usize::from(*self.tiles.last().unwrap()) < count,
                "远控更新块无效"
            );
        } else {
            ensure!(self.tiles.is_empty(), "完整帧不应包含更新块");
        }
        Ok(())
    }

    pub(super) fn decode(self, data: &[u8]) -> Result<Decoded> {
        self.validate()?;
        ensure!(data.len() == self.bytes, "远控更新长度不匹配");
        let full = self.encoding != Encoding::Tiles;
        let rects = if full {
            vec![Rect {
                x: 0,
                y: 0,
                w: self.size.width as usize,
                h: self.size.height as usize,
            }]
        } else {
            self.tiles
                .iter()
                .map(|&id| tile_rect(self.size, id.into()))
                .collect()
        };
        let expected = rects.iter().map(|r| r.w * r.h).sum();
        let pixels = if self.encoding == Encoding::Jpeg {
            let decoder = JpegDecoder::new(Cursor::new(data))?;
            ensure!(
                decoder.dimensions() == (self.size.width, self.size.height)
                    && decoder.color_type() == ColorType::L8,
                "远控 JPEG 尺寸或颜色格式无效"
            );
            let mut gray = vec![0; expected];
            decoder.read_image(&mut gray)?;
            gray
        } else {
            miniz_oxide::inflate::decompress_to_vec_with_limit(data, expected)
                .map_err(|_| anyhow::anyhow!("无法解压远控画面"))?
        };
        ensure!(pixels.len() == expected, "远控更新像素数不匹配");
        let mut patches = Vec::with_capacity(rects.len());
        let mut offset = 0;
        for rect in rects {
            let end = offset + rect.w * rect.h;
            patches.push(Patch {
                at: [rect.x, rect.y],
                size: [rect.w, rect.h],
                pixels: if full {
                    Vec::new()
                } else {
                    pixels[offset..end].to_vec()
                },
            });
            offset = end;
        }
        if full {
            patches[0].pixels = pixels;
        }
        Ok(Decoded {
            size: self.size,
            full,
            bytes: self.bytes,
            patches,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_and_skipped_frames_keep_a_consistent_baseline() {
        let size = Size {
            width: 145,
            height: 93,
        };
        let initial = vec![80; size.area()];
        let (key, wire) = encode(size, &initial, None, Quality::Balanced)
            .unwrap()
            .unwrap();
        assert_eq!(key.decode(&wire).unwrap().patches[0].pixels, initial);
        assert!(
            encode(size, &initial, Some(&initial), Quality::Balanced)
                .unwrap()
                .is_none()
        );
        let mut newest = initial.clone();
        newest[0] = 42;
        *newest.last_mut().unwrap() = 7;
        let (header, wire) = encode(size, &newest, Some(&initial), Quality::Balanced)
            .unwrap()
            .unwrap();
        assert_eq!(header.tiles, [0, 5]);
        let mut reconstructed = initial;
        for patch in header.decode(&wire).unwrap().patches {
            for (y, row) in patch.pixels.chunks_exact(patch.size[0]).enumerate() {
                let dst = (patch.at[1] + y) * size.width as usize + patch.at[0];
                reconstructed[dst..dst + row.len()].copy_from_slice(row);
            }
        }
        assert_eq!(reconstructed, newest);
    }

    #[test]
    fn invalid_tiles_and_oversized_inflate_are_rejected() {
        let size = Size {
            width: 64,
            height: 64,
        };
        let mut header = Frame {
            size,
            encoding: Encoding::Tiles,
            bytes: 1,
            tiles: vec![1],
        };
        assert!(header.validate().is_err());
        header.tiles[0] = 0;
        let wire = miniz_oxide::deflate::compress_to_vec(&vec![0; 4097], 1);
        header.bytes = wire.len();
        assert!(header.decode(&wire).is_err());
    }
}
