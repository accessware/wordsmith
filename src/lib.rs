//! Typing help for wxDragon text boxes, built so screen reader users get as much from it as anyone.
//!
//! - [`completion`]: an editor-style suggestion list for whatever follows a trigger character,
//!   such as "@" for people or "#" for hashtags, spoken without focus leaving the text box.
//! - `spelling` (Windows, behind the feature of that name): a text box that marks misspelled words
//!   where screen readers announce them, and offers suggestions in its menu.

#[cfg(feature = "completion")]
pub mod completion;
#[cfg(all(windows, feature = "spelling"))]
pub mod spelling;
#[cfg(any(feature = "completion", all(windows, feature = "spelling")))]
mod text_pos;
