//! Converts between char indices into a text box's value and the native control's positions.
//! The Windows edit control counts UTF-16 units and a line break as two ("\r\n"), though
//! `get_value` gives "\n".

fn native_width(c: char) -> i64 {
	if c == '\n' && cfg!(windows) { 2 } else { i64::from(c.len_utf16() == 2) + 1 }
}

pub fn to_char(text: &str, pos: i64) -> usize {
	let mut at = 0;
	for (i, c) in text.chars().enumerate() {
		if at >= pos {
			return i;
		}
		at += native_width(c);
	}
	text.chars().count()
}

pub fn to_native(text: &str, index: usize) -> i64 {
	text.chars().take(index).map(native_width).sum()
}

#[cfg(any(test, feature = "completion"))]
pub fn native_len(text: &str) -> i64 {
	text.chars().map(native_width).sum()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn converts_native_positions() {
		let text = "a\nb😀c";
		let nl = if cfg!(windows) { 2 } else { 1 };
		assert_eq!(to_native(text, 3), 2 + nl);
		assert_eq!(to_native(text, 4), 4 + nl);
		assert_eq!(to_char(text, 4 + nl), 4);
		assert_eq!(to_char(text, 100), 5);
		assert_eq!(native_len("😀 "), 3);
	}
}
