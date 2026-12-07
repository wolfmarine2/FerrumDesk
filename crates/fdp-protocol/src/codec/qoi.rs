//! Zero-dependency pure-Rust QOI (Quite OK Image) lossless encoder/decoder operating
//! directly on BGRA8888 tile buffers (no extra byte-swapping pass required).

use crate::error::{ProtocolError, Result};

const QOI_OP_INDEX: u8 = 0x00;
const QOI_OP_DIFF: u8 = 0x40;
const QOI_OP_LUMA: u8 = 0x80;
const QOI_OP_RUN: u8 = 0xC0;
const QOI_OP_RGB: u8 = 0xFE;
const QOI_OP_RGBA: u8 = 0xFF;
const QOI_MASK_2: u8 = 0xC0;

#[inline]
fn color_hash(r: u8, g: u8, b: u8, a: u8) -> usize {
    ((r as usize)
        .wrapping_mul(3)
        .wrapping_add((g as usize).wrapping_mul(5))
        .wrapping_add((b as usize).wrapping_mul(7))
        .wrapping_add((a as usize).wrapping_mul(11)))
        & 63
}

/// Encode a `width x height` BGRA8888 tile into raw QOI opcodes (without file header/footer
/// since tile dimensions are already carried in [`crate::messages::EncodedTile`]).
pub fn encode_bgra(bgra: &[u8]) -> Vec<u8> {
    let pixel_count = bgra.len() / 4;
    let mut out = Vec::with_capacity(pixel_count * 2 + 16);
    let mut index = [[0u8; 4]; 64];
    let mut prev = [0u8, 0u8, 0u8, 255u8]; // [r, g, b, a]
    let mut run = 0u8;

    for i in 0..pixel_count {
        let base = i * 4;
        let px = [bgra[base + 2], bgra[base + 1], bgra[base], bgra[base + 3]];

        if px == prev {
            run += 1;
            if run == 62 || i + 1 == pixel_count {
                out.push(QOI_OP_RUN | (run - 1));
                run = 0;
            }
            continue;
        }

        if run > 0 {
            out.push(QOI_OP_RUN | (run - 1));
            run = 0;
        }

        let idx = color_hash(px[0], px[1], px[2], px[3]);
        if index[idx] == px {
            out.push(QOI_OP_INDEX | (idx as u8));
        } else {
            index[idx] = px;

            if px[3] == prev[3] {
                let vr = px[0].wrapping_sub(prev[0]) as i8;
                let vg = px[1].wrapping_sub(prev[1]) as i8;
                let vb = px[2].wrapping_sub(prev[2]) as i8;

                let vg_r = vr.wrapping_sub(vg);
                let vg_b = vb.wrapping_sub(vg);

                if (-2..=1).contains(&vr) && (-2..=1).contains(&vg) && (-2..=1).contains(&vb) {
                    out.push(
                        QOI_OP_DIFF
                            | (((vr + 2) as u8) << 4)
                            | (((vg + 2) as u8) << 2)
                            | ((vb + 2) as u8),
                    );
                } else if (-32..=31).contains(&vg)
                    && (-8..=7).contains(&vg_r)
                    && (-8..=7).contains(&vg_b)
                {
                    out.push(QOI_OP_LUMA | ((vg + 32) as u8));
                    out.push((((vg_r + 8) as u8) << 4) | ((vg_b + 8) as u8));
                } else {
                    out.push(QOI_OP_RGB);
                    out.push(px[0]);
                    out.push(px[1]);
                    out.push(px[2]);
                }
            } else {
                out.push(QOI_OP_RGBA);
                out.extend_from_slice(&px);
            }
        }
        prev = px;
    }

    out
}

/// Decode raw QOI tile opcodes back into a `pixel_count * 4` BGRA8888 buffer.
pub fn decode_bgra(data: &[u8], pixel_count: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; pixel_count * 4];
    let mut index = [[0u8; 4]; 64];
    let mut px = [0u8, 0u8, 0u8, 255u8];
    let mut run = 0usize;
    let mut p = 0usize;

    for i in 0..pixel_count {
        if run > 0 {
            run -= 1;
        } else {
            if p >= data.len() {
                return Err(ProtocolError::Codec {
                    codec: "qoi",
                    detail: "unexpected EOF while decoding tile".into(),
                });
            }
            let b1 = data[p];
            p += 1;

            if b1 == QOI_OP_RGB {
                if p + 3 > data.len() {
                    return Err(ProtocolError::Codec {
                        codec: "qoi",
                        detail: "truncated QOI_OP_RGB".into(),
                    });
                }
                px[0] = data[p];
                px[1] = data[p + 1];
                px[2] = data[p + 2];
                p += 3;
            } else if b1 == QOI_OP_RGBA {
                if p + 4 > data.len() {
                    return Err(ProtocolError::Codec {
                        codec: "qoi",
                        detail: "truncated QOI_OP_RGBA".into(),
                    });
                }
                px = [data[p], data[p + 1], data[p + 2], data[p + 3]];
                p += 4;
            } else if (b1 & QOI_MASK_2) == QOI_OP_INDEX {
                px = index[(b1 & 0x3F) as usize];
            } else if (b1 & QOI_MASK_2) == QOI_OP_DIFF {
                px[0] = px[0].wrapping_add(((b1 >> 4) & 0x03).wrapping_sub(2));
                px[1] = px[1].wrapping_add(((b1 >> 2) & 0x03).wrapping_sub(2));
                px[2] = px[2].wrapping_add((b1 & 0x03).wrapping_sub(2));
            } else if (b1 & QOI_MASK_2) == QOI_OP_LUMA {
                if p >= data.len() {
                    return Err(ProtocolError::Codec {
                        codec: "qoi",
                        detail: "truncated QOI_OP_LUMA".into(),
                    });
                }
                let b2 = data[p];
                p += 1;
                let vg = (b1 & 0x3F).wrapping_sub(32);
                px[0] = px[0].wrapping_add(vg.wrapping_sub(8).wrapping_add((b2 >> 4) & 0x0F));
                px[1] = px[1].wrapping_add(vg);
                px[2] = px[2].wrapping_add(vg.wrapping_sub(8).wrapping_add(b2 & 0x0F));
            } else if (b1 & QOI_MASK_2) == QOI_OP_RUN {
                run = (b1 & 0x3F) as usize;
            }

            index[color_hash(px[0], px[1], px[2], px[3])] = px;
        }

        let base = i * 4;
        out[base] = px[2];
        out[base + 1] = px[1];
        out[base + 2] = px[0];
        out[base + 3] = px[3];
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qoi_lossless_roundtrip() {
        let mut bgra = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64u8 {
            for x in 0..64u8 {
                if y < 32 {
                    // Flat UI block with crisp text-like stripes
                    let v = if x % 8 == 0 { 240 } else { 30 };
                    bgra.extend_from_slice(&[v, v, v, 255]);
                } else {
                    // Gradient
                    bgra.extend_from_slice(&[x.wrapping_mul(4), y.wrapping_mul(4), x ^ y, 255]);
                }
            }
        }
        let encoded = encode_bgra(&bgra);
        assert!(encoded.len() < bgra.len());
        let decoded = decode_bgra(&encoded, 64 * 64).unwrap();
        assert_eq!(decoded, bgra);
    }
}
