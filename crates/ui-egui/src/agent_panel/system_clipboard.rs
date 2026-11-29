//! The system clipboard for the agent's clipboard tools, on the UI thread.

use figcraft_agent::tools::session_host::Clipboard;

pub(super) struct SystemClipboard;

impl Clipboard for SystemClipboard {
    fn read_text(&mut self) -> Result<Option<String>, String> {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        match clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn write_text(&mut self, text: &str) -> Result<(), String> {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        clipboard.set_text(text).map_err(|error| error.to_string())
    }

    fn read_image(&mut self) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        match clipboard.get_image() {
            Ok(image) => Ok(Some((image.width as u32, image.height as u32, image.bytes.into_owned()))),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn write_image(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        let image = arboard::ImageData { width: width as usize, height: height as usize, bytes: std::borrow::Cow::Borrowed(rgba) };
        clipboard.set_image(image).map_err(|error| error.to_string())
    }
}
