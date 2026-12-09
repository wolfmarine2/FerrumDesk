use anyhow::Result;

use crate::backend::clipboard_cli::{read_clipboard_via_cli, write_clipboard_via_cli};

/// X11 clipboard bridge supporting `CLIPBOARD` selection reads and writes.
#[derive(Default)]
pub struct X11Clipboard {
    last_written: Option<String>,
}

impl X11Clipboard {
    pub fn new() -> Self {
        Self { last_written: None }
    }

    /// Retained for a future native X11 clipboard source; the live server reads the clipboard
    /// off-thread via `clipboard_cli` so this helper is not on the capture hot path.
    #[allow(dead_code)]
    pub fn read_text(&mut self) -> Result<Option<String>> {
        let text = read_clipboard_via_cli(false)?;
        if let Some(ref t) = text {
            if self.last_written.as_deref() == Some(t.as_str()) {
                return Ok(None);
            }
        }
        Ok(text)
    }

    pub fn write_text(&mut self, text: &str) -> Result<()> {
        self.last_written = Some(text.to_string());
        write_clipboard_via_cli(text, false)
    }
}
