//! IME (input method) helpers.
//!
//! On Windows an Enter pressed while the IME is converting arrives in the
//! same batch of events as the conversion's `Ime` events: winit synthesises
//! the key from WM_KEYDOWN before the IME reports the commit. The app's own
//! Enter handling (send, pick, save) runs before egui's text edits sort the
//! IME events first, so such an Enter would also send the message or pick
//! from a list. Discord and browsers treat an Enter that belongs to a
//! conversion as "confirm the conversion, nothing else", and so does
//! [`composing`].

use eframe::egui;

/// True when this frame's events include IME traffic (`Enabled`, `Preedit`,
/// `Commit` or `Disabled`): an Enter in such a frame belongs to the IME's
/// conversion, not to the box the user is typing in. Call it before deciding
/// what an Enter does, and still consume the Enter (an unconsumed one would
/// reach the text edit and add a new line after the committed text).
pub fn composing(ui: &egui::Ui) -> bool {
    ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Ime(_))))
}
