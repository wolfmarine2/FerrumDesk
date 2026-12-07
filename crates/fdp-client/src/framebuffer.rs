use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, Result};
use fdp_protocol::codec::{decode_tile_bgra, Rect};
use fdp_protocol::{CursorUpdate, FrameUpdate};

/// Cached client-side hardware cursor sprite and state.
#[derive(Debug, Clone, Default)]
pub struct CursorState {
    pub visible: bool,
    pub hash: u64,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// Incremental RGBA8888 client framebuffer optimized for `FerrumTerm` (`egui` / OpenGL texture upload).
#[derive(Debug, Clone, Default)]
pub struct ClientFramebuffer {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    /// Contiguous RGBA8888 pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    pub cursor: CursorState,
    pub last_frame_id: u64,
}

impl ClientFramebuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode all tiles in a [`FrameUpdate`] and blit them into the RGBA8888 canvas.
    ///
    /// Returns the list of updated [`Rect`]s so GUI renderers can perform partial GPU uploads.
    pub fn apply_frame_update(&mut self, update: &FrameUpdate) -> Result<Vec<Rect>> {
        let target_len = usize::from(update.width) * usize::from(update.height) * 4;
        if self.width != update.width
            || self.height != update.height
            || self.rgba.len() != target_len
        {
            self.width = update.width;
            self.height = update.height;
            self.rgba.resize(target_len, 0);
        }
        self.display_id = update.display_id;
        self.last_frame_id = update.frame_id;

        let stride = usize::from(self.width) * 4;
        let mut dirty = Vec::with_capacity(update.tiles.len());

        for tile in &update.tiles {
            let bgra = decode_tile_bgra(tile)?;
            let tw = usize::from(tile.width);
            let th = usize::from(tile.height);
            let tx = usize::from(tile.x);
            let ty = usize::from(tile.y);

            if tx + tw > usize::from(self.width) || ty + th > usize::from(self.height) {
                continue;
            }

            let tile_row_bytes = tw * 4;
            for row in 0..th {
                let src = &bgra[row * tile_row_bytes..(row + 1) * tile_row_bytes];
                let dst_start = (ty + row) * stride + tx * 4;
                let dst = &mut self.rgba[dst_start..dst_start + tile_row_bytes];
                // Convert wire BGRA8888 -> straight RGBA8888 for egui / OpenGL / PNG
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

            dirty.push(Rect {
                x: tile.x,
                y: tile.y,
                width: tile.width,
                height: tile.height,
            });
        }

        Ok(dirty)
    }

    /// Update client cursor position and optionally replace the cached RGBA sprite bitmap.
    pub fn apply_cursor_update(&mut self, update: &CursorUpdate) {
        self.cursor.visible = update.visible;
        self.cursor.x = update.x;
        self.cursor.y = update.y;
        self.cursor.hotspot_x = update.hotspot_x;
        self.cursor.hotspot_y = update.hotspot_y;
        if !update.rgba.is_empty() {
            self.cursor.hash = update.hash;
            self.cursor.width = update.width;
            self.cursor.height = update.height;
            self.cursor.rgba = update.rgba.clone();
        }
    }

    /// Save the current RGBA framebuffer to a PNG image file.
    pub fn save_png(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(
            self.width > 0 && self.height > 0 && !self.rgba.is_empty(),
            "cannot save empty framebuffer"
        );
        let file =
            File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
        let writer = BufWriter::new(file);
        let mut encoder = png::Encoder::new(writer, u32::from(self.width), u32::from(self.height));
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder.write_header()?;
        png_writer.write_image_data(&self.rgba)?;
        Ok(())
    }
}
