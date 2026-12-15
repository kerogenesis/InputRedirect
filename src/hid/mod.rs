//! The data the virtual devices speak.
//!
//! Nothing here touches Windows: the reports are plain bytes.

mod keyboard;
mod mouse;
mod scancode;

pub use keyboard::{KeyboardReport, Modifiers};
pub use mouse::{MouseButtons, MouseReport};
pub use scancode::{ScanCode, modifier_of};
