use jpeg_encoder::{ColorType, Encoder as JpegEncoder};
use zune_jpeg::JpegDecoder;

use crate::codec::qoi;
use crate::codec::tile::{
    detect_solid_color, estimate_unique_colors, extract_tile_bgra, hash_tile, Rect,
};
use crate::error::{ProtocolError, Result};
use crate::messages::{CodecId, EncodedTile, PixelFormat, DEFAULT_TILE_SIZE};
use rayon::prelude::*;

/// Configuration for the content-adaptive hybrid tile encoder.
#[derive(Debug, Clone)]
pub struct HybridEncoderConfig {
    pub tile_size: u16,
    /// Lossy JPEG quality (1..=100). Values >= 95 disable lossy JPEG and force lossless.
    pub quality: u8,
    /// Prefer lossless codecs (QOI/LZ4/Zstd) on text and UI tiles.
    pub lossless_text: bool,
    /// Prefer Zstd over LZ4 when available (higher ratio for WAN/SSH links, slightly higher CPU).
    pub prefer_zstd: bool,
    /// Client-negotiated codec allowlist.
    pub allowed_codecs: Vec<CodecId>,
}

impl Default for HybridEncoderConfig {
    fn default() -> Self {
        Self {
            tile_size: DEFAULT_TILE_SIZE,
            quality: 82,
            lossless_text: true,
            prefer_zstd: false,
            allowed_codecs: CodecId::default_pure_rust(),
        }
    }
}

/// Statistics for one encoded frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeSummary {
    pub total_tiles: usize,
    pub dirty_tiles: usize,
    pub solid_tiles: usize,
    pub lossless_tiles: usize,
    pub lossy_tiles: usize,
    pub encoded_bytes: usize,
}

/// Stateful per-display hybrid tile encoder with XXH3 dirty-tile skip.
pub struct HybridTileEncoder {
    config: HybridEncoderConfig,
    width: u16,
    height: u16,
    cols: usize,
    rows: usize,
    prev_hashes: Vec<u64>,
}

impl HybridTileEncoder {
    pub fn new(config: HybridEncoderConfig) -> Self {
        Self {
            config,
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            prev_hashes: Vec::new(),
        }
    }

    pub fn config(&self) -> &HybridEncoderConfig {
        &self.config
    }

    pub fn update_config(&mut self, quality: u8, lossless_text: bool) {
        self.config.quality = quality.clamp(10, 100);
        self.config.lossless_text = lossless_text;
    }

    /// Force the next frame to emit all tiles (keyframe).
    pub fn invalidate(&mut self) {
        self.prev_hashes.clear();
    }

    /// Encode a captured frame into dirty [`EncodedTile`]s.
    ///
    /// When `damage_rects` is `Some(rects)` (e.g., from X11 `XDamage` or Wayland `screencopy`),
    /// only tiles intersecting those damage regions are even hashed or inspected; unchanged tiles
    /// are skipped via XXH3-64 comparison!
    #[allow(clippy::too_many_arguments)]
    pub fn encode_frame(
        &mut self,
        frame: &[u8],
        width: u16,
        height: u16,
        stride_bytes: usize,
        format: PixelFormat,
        damage_rects: Option<&[Rect]>,
        force_keyframe: bool,
    ) -> Result<(Vec<EncodedTile>, bool, EncodeSummary)> {
        let tile_size = self.config.tile_size.max(16);
        let cols = usize::from(width).div_ceil(usize::from(tile_size));
        let rows = usize::from(height).div_ceil(usize::from(tile_size));
        let total_tiles = cols * rows;

        let geometry_changed =
            self.width != width || self.height != height || self.prev_hashes.len() != total_tiles;
        let full_frame = force_keyframe || geometry_changed;

        if geometry_changed {
            self.width = width;
            self.height = height;
            self.cols = cols;
            self.rows = rows;
            self.prev_hashes = vec![0u64; total_tiles];
        }

        let config = &self.config;
        let prev_hashes = &self.prev_hashes;

        // Each candidate is extracted and hashed exactly once. Parallel workers never share the
        // reusable serial scratch buffer or write hash state; results are committed in tile order.
        let mut encoded: Vec<(usize, u64, Result<EncodedTile>)> = (0..total_tiles)
            .into_par_iter()
            .filter_map(|idx| {
                let row = idx / cols;
                let col = idx % cols;
                let x = (col * usize::from(tile_size)) as u16;
                let y = (row * usize::from(tile_size)) as u16;
                let tw = (usize::from(width) - usize::from(x)).min(usize::from(tile_size)) as u16;
                let th = (usize::from(height) - usize::from(y)).min(usize::from(tile_size)) as u16;
                let rect = Rect {
                    x,
                    y,
                    width: tw,
                    height: th,
                };

                if !full_frame {
                    if let Some(damages) = damage_rects {
                        if !damages.iter().any(|d| d.intersects(rect)) {
                            return None;
                        }
                    }
                }

                let mut buf = Vec::with_capacity(usize::from(tw) * usize::from(th) * 4);
                extract_tile_bgra(frame, stride_bytes, format, rect, &mut buf);
                let hash = hash_tile(&buf);
                if !full_frame && prev_hashes[idx] == hash {
                    return None;
                }
                Some((idx, hash, x, y, tw, th, buf))
            })
            .map(|(idx, hash, x, y, tw, th, buf)| {
                let encoded =
                    encode_tile_standalone(&buf, tw, th, config).map(|(codec, data)| EncodedTile {
                        x,
                        y,
                        width: tw,
                        height: th,
                        codec,
                        data,
                    });
                (idx, hash, encoded)
            })
            .collect();

        let mut tiles = Vec::with_capacity(encoded.len());
        let mut summary = EncodeSummary {
            total_tiles,
            ..Default::default()
        };
        for (idx, hash, res) in encoded.drain(..) {
            self.prev_hashes[idx] = hash;
            let tile = res?;
            summary.dirty_tiles += 1;
            summary.encoded_bytes += tile.data.len();
            match tile.codec {
                CodecId::SolidFill => summary.solid_tiles += 1,
                CodecId::Jpeg => summary.lossy_tiles += 1,
                _ => summary.lossless_tiles += 1,
            }
            tiles.push(tile);
        }

        Ok((tiles, full_frame, summary))
    }
}

/// Encode one tile using only local scratch buffers. This is deliberately independent of the
/// encoder's previous-frame state so rayon can run many tiles concurrently.
fn encode_tile_standalone(
    raw: &[u8],
    width: u16,
    height: u16,
    config: &HybridEncoderConfig,
) -> Result<(CodecId, Vec<u8>)> {
    let allows = |codec| config.allowed_codecs.contains(&codec);

    if allows(CodecId::SolidFill) {
        if let Some(color) = detect_solid_color(raw) {
            return Ok((CodecId::SolidFill, color.to_vec()));
        }
    }

    let unique_colors = estimate_unique_colors(raw);
    let prefer_lossy_jpeg = allows(CodecId::Jpeg)
        && config.quality < 95
        && (!config.lossless_text || unique_colors > 56)
        && width >= 8
        && height >= 8;

    if prefer_lossy_jpeg {
        let mut scratch_rgb = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
        if let Ok(jpeg_bytes) =
            encode_jpeg_from_bgra(raw, width, height, config.quality, &mut scratch_rgb)
        {
            if jpeg_bytes.len() * 10 < raw.len() * 6 {
                return Ok((CodecId::Jpeg, jpeg_bytes));
            }
        }
    }

    let mut best: Option<(CodecId, Vec<u8>)> = None;
    if allows(CodecId::Qoi) {
        best = Some((CodecId::Qoi, qoi::encode_bgra(raw)));
    }
    if allows(CodecId::Zstd) && (config.prefer_zstd || unique_colors <= 24) {
        if let Ok(zstd_bytes) = zstd::bulk::compress(raw, 1) {
            if best
                .as_ref()
                .is_none_or(|(_, b)| zstd_bytes.len() < b.len())
            {
                best = Some((CodecId::Zstd, zstd_bytes));
            }
        }
    } else if allows(CodecId::Lz4) {
        let lz4_bytes = lz4_flex::compress_prepend_size(raw);
        if best.as_ref().is_none_or(|(_, b)| lz4_bytes.len() < b.len()) {
            best = Some((CodecId::Lz4, lz4_bytes));
        }
    }
    if let Some((codec, bytes)) = best {
        if bytes.len() < raw.len() || !allows(CodecId::Raw) {
            return Ok((codec, bytes));
        }
    }
    if allows(CodecId::Raw) {
        Ok((CodecId::Raw, raw.to_vec()))
    } else if allows(CodecId::Lz4) {
        Ok((CodecId::Lz4, lz4_flex::compress_prepend_size(raw)))
    } else {
        Err(ProtocolError::Codec {
            codec: "hybrid",
            detail: "no mutually supported codec available".into(),
        })
    }
}

fn encode_jpeg_from_bgra(
    bgra: &[u8],
    width: u16,
    height: u16,
    quality: u8,
    rgb_buf: &mut Vec<u8>,
) -> Result<Vec<u8>> {
    rgb_buf.clear();
    rgb_buf.reserve(usize::from(width) * usize::from(height) * 3);
    for px in bgra.as_chunks::<4>().0 {
        rgb_buf.push(px[2]);
        rgb_buf.push(px[1]);
        rgb_buf.push(px[0]);
    }
    let mut out = Vec::with_capacity(rgb_buf.len() / 4);
    let encoder = JpegEncoder::new(&mut out, quality);
    encoder
        .encode(rgb_buf, width, height, ColorType::Rgb)
        .map_err(|e| ProtocolError::Codec {
            codec: "jpeg",
            detail: e.to_string(),
        })?;
    Ok(out)
}

/// Decode a single [`EncodedTile`] into contiguous BGRA8888 pixels (`width * height * 4` bytes).
pub fn decode_tile_bgra(tile: &EncodedTile) -> Result<Vec<u8>> {
    let pixel_count = usize::from(tile.width) * usize::from(tile.height);
    let expected_bytes = pixel_count * 4;

    match tile.codec {
        CodecId::Raw => {
            if tile.data.len() != expected_bytes {
                return Err(ProtocolError::Codec {
                    codec: "raw",
                    detail: format!("expected {expected_bytes} bytes, got {}", tile.data.len()),
                });
            }
            Ok(tile.data.clone())
        }
        CodecId::SolidFill => {
            if tile.data.len() != 4 {
                return Err(ProtocolError::Codec {
                    codec: "solid",
                    detail: format!("expected 4 bytes, got {}", tile.data.len()),
                });
            }
            let mut out = Vec::with_capacity(expected_bytes);
            for _ in 0..pixel_count {
                out.extend_from_slice(&tile.data);
            }
            Ok(out)
        }
        CodecId::Qoi => qoi::decode_bgra(&tile.data, pixel_count),
        CodecId::Lz4 => {
            let decoded = lz4_flex::decompress_size_prepended(&tile.data).map_err(|e| {
                ProtocolError::Codec {
                    codec: "lz4",
                    detail: e.to_string(),
                }
            })?;
            if decoded.len() != expected_bytes {
                return Err(ProtocolError::Codec {
                    codec: "lz4",
                    detail: format!("expected {expected_bytes} bytes, got {}", decoded.len()),
                });
            }
            Ok(decoded)
        }
        CodecId::Zstd => {
            let decoded = zstd::bulk::decompress(&tile.data, expected_bytes).map_err(|e| {
                ProtocolError::Codec {
                    codec: "zstd",
                    detail: e.to_string(),
                }
            })?;
            if decoded.len() != expected_bytes {
                return Err(ProtocolError::Codec {
                    codec: "zstd",
                    detail: format!("expected {expected_bytes} bytes, got {}", decoded.len()),
                });
            }
            Ok(decoded)
        }
        CodecId::Jpeg => {
            let mut decoder = JpegDecoder::new(&tile.data);
            let rgb = decoder.decode().map_err(|e| ProtocolError::Codec {
                codec: "jpeg",
                detail: format!("{e:?}"),
            })?;
            if rgb.len() != pixel_count * 3 {
                return Err(ProtocolError::Codec {
                    codec: "jpeg",
                    detail: format!(
                        "unexpected RGB len {}, expected {}",
                        rgb.len(),
                        pixel_count * 3
                    ),
                });
            }
            let mut out = Vec::with_capacity(expected_bytes);
            for px in rgb.as_chunks::<3>().0 {
                out.push(px[2]);
                out.push(px[1]);
                out.push(px[0]);
                out.push(255);
            }
            Ok(out)
        }
        other => Err(ProtocolError::UnsupportedCodec(other as u8)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_encoder_skips_unchanged_and_picks_codecs() {
        let width = 128u16;
        let height = 128u16;
        let mut fb = vec![0u8; usize::from(width) * usize::from(height) * 4];

        // Top-left 64x64: solid dark slate (SolidFill)
        // Top-right 64x64: crisp terminal stripes (QOI/LZ4/Zstd lossless)
        // Bottom-left 64x64: rich photographic gradient (JPEG)
        // Bottom-right 64x64: solid blue (SolidFill)
        for y in 0..128usize {
            for x in 0..128usize {
                let off = (y * 128 + x) * 4;
                if x < 64 && y < 64 {
                    fb[off..off + 4].copy_from_slice(&[30, 30, 30, 255]);
                } else if x >= 64 && y < 64 {
                    let c = if (x + y) % 7 == 0 { 220 } else { 24 };
                    fb[off..off + 4].copy_from_slice(&[c, c, c, 255]);
                } else if x < 64 && y >= 64 {
                    let r = ((x * 4) % 256) as u8;
                    let g = ((y * 4) % 256) as u8;
                    let b = (((x * 3 + y * 5) ^ (x * y)) % 256) as u8;
                    fb[off..off + 4].copy_from_slice(&[b, g, r, 255]);
                } else {
                    fb[off..off + 4].copy_from_slice(&[200, 100, 50, 255]);
                }
            }
        }

        let mut enc = HybridTileEncoder::new(HybridEncoderConfig::default());
        let (tiles, full, summary) = enc
            .encode_frame(
                &fb,
                width,
                height,
                128 * 4,
                PixelFormat::Bgra8888,
                None,
                false,
            )
            .unwrap();
        assert!(full);
        assert_eq!(tiles.len(), 4);
        assert_eq!(summary.solid_tiles, 2);
        assert_eq!(summary.lossless_tiles, 1);
        assert_eq!(summary.lossy_tiles, 1);

        // Decode every tile cleanly
        for tile in &tiles {
            let px = decode_tile_bgra(tile).unwrap();
            assert_eq!(px.len(), 64 * 64 * 4);
        }

        // Second identical frame emits ZERO tiles!
        let (tiles2, full2, summary2) = enc
            .encode_frame(
                &fb,
                width,
                height,
                128 * 4,
                PixelFormat::Bgra8888,
                None,
                false,
            )
            .unwrap();
        assert!(!full2);
        assert!(tiles2.is_empty());
        assert_eq!(summary2.dirty_tiles, 0);
    }
}
