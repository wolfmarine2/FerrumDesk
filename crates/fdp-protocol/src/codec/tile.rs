use xxhash_rust::xxh3::xxh3_64;

use crate::messages::PixelFormat;

/// Rectangle in display pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn intersects(self, other: Self) -> bool {
        let x1 = u32::from(self.x);
        let y1 = u32::from(self.y);
        let x2 = x1 + u32::from(self.width);
        let y2 = y1 + u32::from(self.height);

        let ox1 = u32::from(other.x);
        let oy1 = u32::from(other.y);
        let ox2 = ox1 + u32::from(other.width);
        let oy2 = oy1 + u32::from(other.height);

        x1 < ox2 && ox1 < x2 && y1 < oy2 && oy1 < y2
    }
}

/// Extract a rectangular tile from a full-screen pixel buffer into contiguous BGRA8888 bytes.
pub fn extract_tile_bgra(
    frame: &[u8],
    stride_bytes: usize,
    format: PixelFormat,
    rect: Rect,
    out: &mut Vec<u8>,
) {
    let tw = usize::from(rect.width);
    let th = usize::from(rect.height);
    out.clear();
    out.resize(tw * th * 4, 0);

    let x_off = usize::from(rect.x) * 4;
    let row_bytes = tw * 4;

    match format {
        PixelFormat::Bgra8888 => {
            for row in 0..th {
                let src_start = (usize::from(rect.y) + row) * stride_bytes + x_off;
                let dst_start = row * row_bytes;
                out[dst_start..dst_start + row_bytes]
                    .copy_from_slice(&frame[src_start..src_start + row_bytes]);
            }
        }
        PixelFormat::Bgrx8888 => {
            for row in 0..th {
                let src_start = (usize::from(rect.y) + row) * stride_bytes + x_off;
                let dst_start = row * row_bytes;
                let src = &frame[src_start..src_start + row_bytes];
                let dst = &mut out[dst_start..dst_start + row_bytes];
                for (s, d) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
        }
        PixelFormat::Rgba8888 => {
            for row in 0..th {
                let src_start = (usize::from(rect.y) + row) * stride_bytes + x_off;
                let dst_start = row * row_bytes;
                let src = &frame[src_start..src_start + row_bytes];
                let dst = &mut out[dst_start..dst_start + row_bytes];
                for (s, d) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
        }
        PixelFormat::Rgbx8888 => {
            for row in 0..th {
                let src_start = (usize::from(rect.y) + row) * stride_bytes + x_off;
                let dst_start = row * row_bytes;
                let src = &frame[src_start..src_start + row_bytes];
                let dst = &mut out[dst_start..dst_start + row_bytes];
                for (s, d) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
    }
}

/// Compute a fast XXH3-64 fingerprint of a tile buffer for zero-overhead dirty-tile skip.
#[inline]
pub fn hash_tile(bgra: &[u8]) -> u64 {
    xxh3_64(bgra)
}

/// Check if every pixel in a BGRA tile has the exact same color; if so, return that pixel.
pub fn detect_solid_color(bgra: &[u8]) -> Option<[u8; 4]> {
    if bgra.len() < 4 {
        return None;
    }
    let first = [bgra[0], bgra[1], bgra[2], bgra[3]];
    if bgra.as_chunks::<4>().0.iter().all(|px| *px == first) {
        Some(first)
    } else {
        None
    }
}

/// Heuristic estimator of visual complexity in a tile.
///
/// Counts distinct quantized RGB colors sampled across the tile. Desktop UI, terminal text,
/// and code editors typically have <= 48 distinct quantized colors (so lossless QOI/LZ4/Zstd
/// gives crystal-clear fonts AND smaller bytes than JPEG), whereas photographs, video frames,
/// and 3D gradients have high color diversity and benefit greatly from adaptive JPEG.
pub fn estimate_unique_colors(bgra: &[u8]) -> usize {
    // 12-bit quantized RGB bitset (4096 bits = 64 x u64 = 512 bytes on stack).
    let mut seen = [0u64; 64];
    let mut count = 0usize;
    // Sample every 2nd pixel for speed (~2048 pixels for a 64x64 tile).
    for px in bgra.as_chunks::<4>().0.iter().step_by(2) {
        let key = (((px[2] as usize) >> 4) << 8)
            | (((px[1] as usize) >> 4) << 4)
            | ((px[0] as usize) >> 4);
        let word = key >> 6;
        let bit = 1u64 << (key & 63);
        if (seen[word] & bit) == 0 {
            seen[word] |= bit;
            count += 1;
            if count > 96 {
                return count;
            }
        }
    }
    count
}
