//! The menu that offers suggestions for a mistake, above the usual editing commands.

use windows::{
	Win32::{
		Foundation::{HWND, POINT},
		Graphics::Gdi::ClientToScreen,
		System::{DataExchange::IsClipboardFormatAvailable, Ole::CF_UNICODETEXT},
		UI::{
			Controls::{EM_CANUNDO, EM_CHARFROMPOS, EM_LINEINDEX, EM_SCROLLCARET, EM_SETSEL},
			WindowsAndMessaging::{
				AppendMenuW, CreatePopupMenu, DestroyMenu, HMENU, MF_GRAYED, MF_SEPARATOR, MF_STRING, TPM_RETURNCMD,
				TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_CLEAR, WM_COPY, WM_CUT, WM_PASTE, WM_UNDO,
			},
		},
	},
	core::{HSTRING, PCWSTR},
};

use super::{
	checker::{self, Mistake},
	control::{caret_bottom, check_all_again, mistake_at, read_selection, read_text, replace, send},
};

/// What a menu item does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Command {
	/// Puts this in place of the mistake.
	Use(String),
	DeleteRepeated,
	Add,
	Ignore,
	/// Sends a message that the control handles itself.
	Edit(u32),
	SelectAll,
}

/// One menu item. Without a command, it only says something.
struct Item {
	label: String,
	command: Option<Command>,
}

/// What can be done to the text now.
#[allow(clippy::struct_excessive_bools, reason = "they have nothing to do with each other")]
#[derive(Clone, Copy)]
struct Able {
	undo: bool,
	/// Whether something is selected.
	copy: bool,
	paste: bool,
	select_all: bool,
}

fn item(label: impl Into<String>, command: Command) -> Item {
	Item { label: label.into(), command: Some(command) }
}

/// The menu's items, in groups to be kept apart.
fn groups(mistake: Option<(&Mistake, &str, Vec<String>)>, able: Able) -> Vec<Vec<Item>> {
	let mut groups = Vec::new();
	if let Some((mistake, word, suggestions)) = mistake {
		// An "&" in a label marks the letter after it.
		let shown = word.replace('&', "&&");
		if mistake.repeated {
			groups.push(vec![item(format!("Delete repeated \"{shown}\""), Command::DeleteRepeated)]);
		} else {
			let mut fixes: Vec<_> =
				suggestions.into_iter().map(|s| item(s.replace('&', "&&"), Command::Use(s))).collect();
			if fixes.is_empty() {
				fixes.push(Item { label: "No suggestions".into(), command: None });
			}
			groups.push(fixes);
			groups.push(vec![
				item(format!("Add \"{shown}\" to dict&ionary"), Command::Add),
				item(format!("I&gnore \"{shown}\""), Command::Ignore),
			]);
		}
	}
	let edit =
		|label: &str, command: Command, able: bool| Item { label: label.into(), command: able.then_some(command) };
	groups.push(vec![edit("&Undo", Command::Edit(WM_UNDO), able.undo)]);
	groups.push(vec![
		edit("Cu&t", Command::Edit(WM_CUT), able.copy),
		edit("&Copy", Command::Edit(WM_COPY), able.copy),
		edit("&Paste", Command::Edit(WM_PASTE), able.paste),
		edit("&Delete", Command::Edit(WM_CLEAR), able.copy),
	]);
	groups.push(vec![edit("Select &all", Command::SelectAll, able.select_all)]);
	groups
}

/// Shows the menu and waits. `at` is where it was asked for on the screen, or nowhere if from the
/// keyboard, which means the caret.
pub fn show(hwnd: HWND, at: Option<POINT>) {
	let (start, end) = read_selection(hwnd);
	let offset = at.map_or(start, |at| {
		let mut zero = POINT::default();
		let _ = unsafe { ClientToScreen(hwnd, &raw mut zero) };
		let (x, y) = (at.x - zero.x, at.y - zero.y);
		let packed = (x as u32 & 0xFFFF) | ((y as u32 & 0xFFFF) << 16);
		offset_from(send(hwnd, EM_CHARFROMPOS, 0, packed as isize), hwnd)
	});
	let mistake = mistake_at(hwnd, offset);
	let suggestions = mistake.as_ref().filter(|(m, _)| !m.repeated).map(|(m, word)| checker::suggestions(word, m));
	let len = read_text(hwnd).len();
	let able = Able {
		undo: send(hwnd, EM_CANUNDO, 0, 0) != 0,
		copy: start != end,
		paste: unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0.into()) }.is_ok(),
		select_all: len > 0 && (start, end) != (0, len),
	};
	let shown = mistake.as_ref().map(|(m, word)| (m, word.as_str(), suggestions.unwrap_or_default()));
	let at = at.unwrap_or_else(|| {
		let mut at = caret_bottom(hwnd);
		let _ = unsafe { ClientToScreen(hwnd, &raw mut at) };
		at
	});
	let Some(command) = choose(hwnd, at, groups(shown, able)) else { return };
	run(hwnd, command, mistake);
}

/// `EM_CHARFROMPOS` gives only the low 16 bits of an offset, and the line's in the rest. In longer
/// texts the rest of the offset is found from the line.
fn offset_from(found: isize, hwnd: HWND) -> usize {
	let (low, line) = (found as usize & 0xFFFF, (found as usize >> 16) & 0xFFFF);
	let line_start = send(hwnd, EM_LINEINDEX, line, 0).max(0) as usize;
	line_start + (low.wrapping_sub(line_start) & 0xFFFF)
}

fn choose(hwnd: HWND, at: POINT, groups: Vec<Vec<Item>>) -> Option<Command> {
	let mut commands = Vec::new();
	unsafe {
		let menu: HMENU = CreatePopupMenu().ok()?;
		for (i, group) in groups.into_iter().enumerate() {
			if i > 0 {
				let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
			}
			for item in group {
				let flags = if item.command.is_some() { MF_STRING } else { MF_STRING | MF_GRAYED };
				// Numbered from 1, as 0 means that nothing was chosen.
				commands.push(item.command);
				let _ = AppendMenuW(menu, flags, commands.len(), &HSTRING::from(item.label));
			}
		}
		let chosen = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, at.x, at.y, hwnd, None);
		let _ = DestroyMenu(menu);
		commands.into_iter().nth(usize::try_from(chosen.0).ok()?.checked_sub(1)?)?
	}
}

fn run(hwnd: HWND, command: Command, mistake: Option<(Mistake, String)>) {
	match command {
		Command::Edit(message) => {
			send(hwnd, message, 0, 0);
			return;
		}
		Command::SelectAll => {
			send(hwnd, EM_SETSEL, 0, -1);
			return;
		}
		_ => {}
	}
	let Some((mistake, word)) = mistake else { return };
	let text = read_text(hwnd);
	let range = mistake.range;
	// Something else may have changed the text while the menu was open.
	if text.get(range.clone()).is_none_or(|now| String::from_utf16_lossy(now) != word) {
		return;
	}
	match command {
		Command::Use(fix) => replace(hwnd, range.start, range.end, &fix),
		Command::DeleteRepeated => {
			let spaces = text[..range.start].iter().rev().take_while(|&&u| u == u16::from(b' ')).count();
			replace(hwnd, range.start - spaces, range.end, "");
		}
		Command::Add => {
			checker::add(&word);
			check_all_again();
		}
		Command::Ignore => {
			checker::ignore(&word);
			check_all_again();
		}
		Command::Edit(_) | Command::SelectAll => {}
	}
	send(hwnd, EM_SCROLLCARET, 0, 0);
}

#[cfg(test)]
mod tests {
	use super::*;

	const NOTHING: Able = Able { undo: false, copy: false, paste: false, select_all: false };

	fn labels(groups: &[Vec<Item>]) -> Vec<&str> {
		groups.iter().flatten().map(|i| i.label.as_str()).collect()
	}

	#[test]
	fn suggestions_come_first() {
		let mistake = Mistake { range: 0..4, repeated: false, replacement: None };
		let groups = groups(Some((&mistake, "wrod", vec!["word".into(), "R&D".into()])), NOTHING);
		assert_eq!(labels(&groups)[..4], ["word", "R&&D", "Add \"wrod\" to dict&ionary", "I&gnore \"wrod\""]);
		assert_eq!(groups[0][1].command, Some(Command::Use("R&D".into())));
	}

	#[test]
	fn no_mistake_leaves_only_editing() {
		let groups = groups(None, Able { copy: true, ..NOTHING });
		assert_eq!(labels(&groups), ["&Undo", "Cu&t", "&Copy", "&Paste", "&Delete", "Select &all"]);
		let usable: Vec<_> =
			groups.iter().flatten().filter(|i| i.command.is_some()).map(|i| i.label.as_str()).collect();
		assert_eq!(usable, ["Cu&t", "&Copy", "&Delete"]);
	}
}
