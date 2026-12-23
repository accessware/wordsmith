//! A multi-line text box that checks spelling and tells screen readers about it.
//!
//! Mistakes are underlined, and marked in the text itself, so a screen reader announces them
//! wherever it reads, as it does in a browser. Shift+F10, the Applications key or a right-click on
//! one offers suggestions, above the usual Cut, Copy and Paste.
//!
//! Windows only. This isn't a [`TextCtrl`](wxdragon::prelude::TextCtrl): NVDA doesn't use UI
//! Automation, which is what carries the mistakes, for the ordinary edit control. So the native
//! control is used under another name, with editing left to it.
//!
//! Suggestions from the `completion` module work in it too.
//!
//! ```no_run
//! # use wxdragon::prelude::*;
//! # use wordsmith::spelling::TextBox;
//! # fn build(parent: &Panel, sizer: BoxSizer) {
//! let message = TextBox::new(parent, "Message");
//! sizer.add(&message.panel(), 1, SizerFlag::Expand | SizerFlag::All, 8);
//! message.on_text_changed(move || println!("{}", message.value()));
//! # }
//! ```

// Win32 packs coordinates and indices into message words and takes raw pointers, so these would
// only flag the calls themselves.
#![allow(
	clippy::cast_possible_truncation,
	clippy::cast_possible_wrap,
	clippy::cast_precision_loss,
	clippy::cast_sign_loss,
	reason = "Win32 FFI: packed message words, coordinates and raw pointers"
)]

mod checker;
mod control;
mod menu;
mod text;

use std::ops::Range;

use wxdragon::prelude::*;

#[cfg(feature = "completion")]
use crate::completion::Field;
use crate::text_pos;

/// How spelling is checked, in every [`TextBox`] of the thread. See [`configure`].
#[derive(Clone, Debug)]
pub struct Settings {
	/// Whether to check at all.
	pub enabled: bool,
	/// The tag of the language to check, such as "en-GB", from [`languages`]. Empty means the
	/// user's Windows language.
	pub language: String,
	/// Whether to leave a run of characters without spaces alone, whatever is wrong in it. By
	/// default [`is_link_or_tag`].
	pub skip: fn(&str) -> bool,
}

impl Default for Settings {
	fn default() -> Self {
		Self { enabled: true, language: String::new(), skip: is_link_or_tag }
	}
}

/// Applies `settings`, checking every open box again.
pub fn configure(settings: Settings) {
	checker::configure(settings);
	control::check_all_again();
}

/// The languages Windows can check, as tag and display name, sorted by name.
#[must_use]
pub fn languages() -> Vec<(String, String)> {
	checker::languages()
}

/// Whether `token` is a link, an email address, a mention or a hashtag.
#[must_use]
pub fn is_link_or_tag(token: &str) -> bool {
	let token = token.trim_start_matches(|c: char| c.is_ascii_punctuation() && !matches!(c, '@' | '#'));
	token.starts_with(['@', '#'])
		|| token.contains("://")
		|| token.get(..4).is_some_and(|start| start.eq_ignore_ascii_case("www."))
		|| token.split_once('@').is_some_and(|(_, domain)| domain.contains('.'))
}

/// A multi-line text box that checks spelling. Copies refer to the same box, and once it has been
/// destroyed they do nothing.
#[derive(Clone, Copy)]
pub struct TextBox {
	panel: Panel,
	control: control::Control,
}

impl TextBox {
	/// Creates an empty box. Screen readers call it `label`.
	///
	/// # Panics
	///
	/// If Windows can't create the control.
	#[must_use]
	pub fn new(parent: &dyn WxWidget, label: &str) -> Self {
		let panel = Panel::builder(parent).build();
		Self { panel, control: control::Control::new(panel.get_handle(), label) }
	}

	/// What to add to a sizer. The box fills it, and focusing it focuses the box.
	#[must_use]
	pub const fn panel(&self) -> Panel {
		self.panel
	}

	/// The text, with "\n" between lines.
	#[must_use]
	pub fn value(&self) -> String {
		String::from_utf16_lossy(&self.control.text()).replace("\r\n", "\n")
	}

	/// Replaces all the text, and puts the caret at its start.
	pub fn set_value(&self, value: &str) {
		self.control.set_text(&to_native_lines(value));
	}

	/// Where the caret is, as a char index into [`Self::value`].
	#[must_use]
	pub fn caret(&self) -> usize {
		text_pos::to_char(&self.value(), self.control.caret() as i64)
	}

	/// Replaces a range of char indices into [`Self::value`], leaving the caret after what's put
	/// there. It can be undone.
	pub fn replace(&self, range: Range<usize>, with: &str) {
		let text = self.value();
		let at = |index| text_pos::to_native(&text, index) as usize;
		self.control.replace(at(range.start), at(range.end), &to_native_lines(with));
	}

	/// Moves the keyboard focus here.
	pub fn set_focus(&self) {
		self.control.set_focus();
	}

	/// Whether the keyboard focus is here.
	#[must_use]
	pub fn has_focus(&self) -> bool {
		self.control.has_focus()
	}

	/// Calls `changed` whenever the text changes, whoever changed it. Replaces any earlier one.
	pub fn on_text_changed(&self, changed: impl Fn() + 'static) {
		self.control.on_text_changed(changed);
	}
}

/// Ends lines the way the native control wants.
fn to_native_lines(text: &str) -> String {
	text.replace("\r\n", "\n").replace('\n', "\r\n")
}

#[cfg(feature = "completion")]
impl Field for TextBox {
	fn text(&self) -> String {
		self.value()
	}

	fn caret(&self) -> usize {
		Self::caret(self)
	}

	fn replace(&self, range: Range<usize>, with: &str) {
		Self::replace(self, range, with);
	}

	fn has_focus(&self) -> bool {
		Self::has_focus(self)
	}

	fn set_focus(&self) {
		Self::set_focus(self);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn links_and_tags_are_recognised() {
		for token in
			["https://exampel.com", "(www.exampel.com)", "me@mial.com,", "@Aryn", "(@Aryn@exampel.social)", "#wrod"]
		{
			assert!(is_link_or_tag(token), "{token}");
		}
		for token in ["wrod", "wrod.", "a@b", "(wrod)", "日本語"] {
			assert!(!is_link_or_tag(token), "{token}");
		}
	}
}
