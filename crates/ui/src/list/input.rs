//! Where a list's keys come from. The toolkit never reads a key itself:
//! the host turns the keys of its own keymap into list [`Input`]s and
//! installs that reading once ([`install`]), so a rebinding in the host
//! changes what a list does. Without one a list takes no keys.
use super::nav::Input;
use std::sync::RwLock;

/// The host's reading of this frame's list keys at frame time `now`.
pub type Reader = fn(&egui::Context, f64) -> Vec<Input>;

static READER: RwLock<Option<Reader>> = RwLock::new(None);

/// Install the host's key reading; the last one installed is used.
pub fn install(reader: Reader) {
    if let Ok(mut held) = READER.write() {
        *held = Some(reader);
    }
}

/// This frame's list inputs, as the host reads them.
pub fn inputs(ctx: &egui::Context, now: f64) -> Vec<Input> {
    let reader = READER.read().ok().and_then(|held| *held);
    reader.map(|read| read(ctx, now)).unwrap_or_default()
}
