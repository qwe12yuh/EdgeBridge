// SPDX-License-Identifier: MIT

pub const MAX_TEXT_BYTES: usize = 64 * 1024;

pub trait Clipboard {
    fn available(&self) -> bool {
        true
    }
    fn read(&mut self) -> Option<String>;
    fn write(&mut self, text: String);
}

pub(crate) fn bounded(clipboard: &mut impl Clipboard) -> Option<String> {
    clipboard.read().filter(|text| text.len() <= MAX_TEXT_BYTES)
}

#[cfg(any(target_os = "macos", windows))]
pub struct Native(pub Option<arboard::Clipboard>);

#[cfg(any(target_os = "macos", windows))]
impl Clipboard for Native {
    fn available(&self) -> bool {
        self.0.is_some()
    }

    fn read(&mut self) -> Option<String> {
        self.0.as_mut()?.get_text().ok()
    }

    fn write(&mut self, text: String) {
        if let Some(clipboard) = &mut self.0 {
            let _ = clipboard.set_text(text);
        }
    }
}
