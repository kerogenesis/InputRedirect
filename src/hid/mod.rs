//! The data the virtual devices speak.
//!
//! Nothing in this module touches Windows, so all of it is tested directly.

mod keyboard;
mod mouse;
mod scancode;

pub use keyboard::{KeyboardReport, Modifiers};
pub use mouse::{MouseButtons, MouseReport};
pub use scancode::{ScanCode, modifier_of};
