//! Typing help for wxDragon text boxes, built so screen reader users get as much from it as anyone.
//!
//! - [`completion`]: an editor-style suggestion list for whatever follows a trigger character,
//!   such as "@" for people or "#" for hashtags, spoken without focus leaving the text box.

#[cfg(feature = "completion")]
pub mod completion;
#[cfg(feature = "completion")]
mod text_pos;
