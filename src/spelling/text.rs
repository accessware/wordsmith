//! Describes the text of a box to screen readers, as an `AccessKit` tree.

use std::{ffi::c_void, mem};

use accesskit::{
	Action, Node, NodeId, Rect, Role, TextDirection, TextPosition, TextSelection, TreeId, TreeInfo, TreeUpdate,
};
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::{
	Foundation::{HWND, RECT, SIZE},
	Graphics::Gdi::{GetDC, GetTextExtentPoint32W, GetTextMetricsW, HGDIOBJ, ReleaseDC, SelectObject, TEXTMETRICW},
	UI::{
		Controls::EM_POSFROMCHAR,
		WindowsAndMessaging::{GetClientRect, WM_GETFONT},
	},
};

use super::{checker::Mistake, control::send};

const ROOT: NodeId = NodeId(0);
/// `AccessKit` stores word starts as `u8`, so a run can't be longer.
const MAX_RUN: usize = 256;

/// A character as the user moves over it. Offsets are in UTF-16 units, `bytes` in UTF-8.
#[derive(Clone, Debug)]
struct Character {
	start: usize,
	bytes: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
	Misspelled,
	Repeated,
}

/// A stretch of one line that is either all one mistake or none at all.
#[derive(Clone, Debug)]
pub struct Run {
	id: NodeId,
	line: usize,
	start: usize,
	text: String,
	characters: Vec<Character>,
	word_starts: Vec<u8>,
	pub fault: Option<Fault>,
	/// Where it is in the window, if it's on a line in view.
	pub area: Option<RECT>,
}

fn is_space(character: &str) -> bool {
	character.chars().all(char::is_whitespace)
}

pub fn build_runs(text: &[u16], lines: &[usize], mistakes: &[Mistake]) -> Vec<Run> {
	let mistake_at = |at: usize| mistakes.iter().position(|m| m.range.contains(&at));
	let fault = |i: usize| if mistakes[i].repeated { Fault::Repeated } else { Fault::Misspelled };
	let mut runs: Vec<Run> = Vec::new();
	// What came before the character at hand: nothing or a line break, or a space.
	let (mut fresh, mut after_space) = (true, false);
	for (line, &line_start) in lines.iter().enumerate() {
		let line_end = lines.get(line + 1).copied().unwrap_or(text.len());
		let line_text = String::from_utf16_lossy(&text[line_start..line_end]);
		let new_run = |segment: usize, start: usize, mistake: Option<usize>| Run {
			id: NodeId(((line as u64 + 1) << 20) | segment as u64),
			line,
			start,
			text: String::new(),
			characters: Vec::new(),
			word_starts: Vec::new(),
			fault: mistake.map(fault),
			area: None,
		};
		let (mut at, mut segment) = (line_start, 0);
		let mut mistake = mistake_at(at);
		let mut run = new_run(segment, at, mistake);
		for cluster in line_text.graphemes(true) {
			// AccessKit stores character lengths as `u8`.
			let pieces = if cluster.len() > usize::from(u8::MAX) {
				cluster.split_inclusive(|_: char| true).collect()
			} else {
				vec![cluster]
			};
			for character in pieces {
				let here = mistake_at(at);
				if !run.characters.is_empty() && (here != mistake || run.characters.len() == MAX_RUN) {
					segment += 1;
					runs.push(mem::replace(&mut run, new_run(segment, at, here)));
				}
				mistake = here;
				let line_break = character.ends_with('\n');
				if fresh || line_break || (after_space && !is_space(character)) {
					run.word_starts.push(run.characters.len() as u8);
				}
				(fresh, after_space) = (line_break, is_space(character));
				run.characters.push(Character { start: at, bytes: character.len() as u8 });
				run.text.push_str(character);
				at += character.encode_utf16().count();
			}
		}
		runs.push(run);
	}
	runs
}

/// Finds the run and character for an offset into the text.
fn locate(runs: &[Run], at: usize) -> TextPosition {
	let run = &runs[runs.partition_point(|r| r.start <= at).max(1) - 1];
	TextPosition { node: run.id, character_index: run.characters.partition_point(|c| c.start < at) }
}

/// The reverse of [`locate`].
pub fn offset_of(runs: &[Run], position: &TextPosition) -> Option<usize> {
	let run = runs.iter().find(|r| r.id == position.node)?;
	let end = run.start + run.text.encode_utf16().count();
	Some(run.characters.get(position.character_index).map_or(end, |c| c.start))
}

/// What to say about a box, besides its text.
pub struct About<'a> {
	pub label: &'a str,
	pub multiline: bool,
	pub enabled: bool,
	/// The first line in view.
	pub first_line: usize,
	/// The end of the selection that stays put, and the one that moves.
	pub selection: (usize, usize),
}

/// Builds the tree, noting in `runs` where they are. Only lines in view get a place, since finding
/// it asks the control about each character.
pub fn build_tree(hwnd: HWND, about: &About<'_>, runs: &mut [Run]) -> TreeUpdate {
	let mut root = Node::new(if about.multiline { Role::MultilineTextInput } else { Role::TextInput });
	root.set_label(about.label);
	if !about.enabled {
		root.set_disabled();
	}
	let (anchor, focus) = about.selection;
	root.set_children(runs.iter().map(|r| r.id).collect::<Vec<_>>());
	root.set_text_selection(TextSelection { anchor: locate(runs, anchor), focus: locate(runs, focus) });
	root.add_action(Action::Focus);
	root.add_action(Action::SetTextSelection);
	root.add_action(Action::ReplaceSelectedText);
	let mut area = RECT::default();
	let _ = unsafe { GetClientRect(hwnd, &raw mut area) };
	root.set_bounds(Rect { x0: 0.0, y0: 0.0, x1: area.right.into(), y1: area.bottom.into() });
	let metrics = place(hwnd, runs, about.first_line, area.bottom);
	let mut nodes = vec![(ROOT, root)];
	for (i, (run, metrics)) in runs.iter().zip(metrics).enumerate() {
		let mut node = Node::new(Role::TextRun);
		node.set_value(run.text.as_str());
		node.set_character_lengths(run.characters.iter().map(|c| c.bytes).collect::<Vec<_>>());
		node.set_word_starts(run.word_starts.clone());
		node.set_text_direction(TextDirection::LeftToRight);
		match run.fault {
			Some(Fault::Misspelled) => node.set_is_spelling_error(),
			Some(Fault::Repeated) => node.set_is_grammar_error(),
			None => {}
		}
		if let Some(previous) = i.checked_sub(1).map(|i| &runs[i]).filter(|r| r.line == run.line) {
			node.set_previous_on_line(previous.id);
		}
		if let Some(next) = runs.get(i + 1).filter(|r| r.line == run.line) {
			node.set_next_on_line(next.id);
		}
		if let (Some(area), Some((positions, widths))) = (run.area, metrics) {
			node.set_character_positions(positions);
			node.set_character_widths(widths);
			node.set_bounds(Rect {
				x0: area.left.into(),
				y0: area.top.into(),
				x1: area.right.into(),
				y1: area.bottom.into(),
			});
		}
		nodes.push((run.id, node));
	}
	TreeUpdate { nodes, tree: Some(TreeInfo::new(ROOT)), tree_id: TreeId::ROOT, focus: ROOT }
}

/// The position of each character within its run, and the width of each.
type Metrics = Option<(Vec<f32>, Vec<f32>)>;

/// Finds where the runs in view are.
fn place(hwnd: HWND, runs: &mut [Run], first_line: usize, bottom: i32) -> Vec<Metrics> {
	// Two signed 16-bit coordinates packed together, or -1 past the end.
	let position = |at: usize| match send(hwnd, EM_POSFROMCHAR, at, 0) {
		-1 => None,
		packed => Some((i32::from(packed as i16), i32::from((packed >> 16) as i16))),
	};
	let mut all = Vec::with_capacity(runs.len());
	unsafe {
		let dc = GetDC(Some(hwnd));
		let old = SelectObject(dc, HGDIOBJ(send(hwnd, WM_GETFONT, 0, 0) as *mut c_void));
		let mut font = TEXTMETRICW::default();
		let _ = GetTextMetricsW(dc, &raw mut font);
		let mut next_top = 0;
		for run in runs {
			if run.line < first_line || next_top > bottom {
				all.push(None);
				continue;
			}
			let (left, top) = position(run.start).unwrap_or((1, next_top));
			let (mut positions, mut widths) = (Vec::new(), Vec::new());
			let (mut right, mut from) = (left, 0);
			for character in &run.characters {
				let piece = &run.text[from..from + usize::from(character.bytes)];
				from += piece.len();
				let x = position(character.start).map_or(right, |(x, _)| x);
				let mut size = SIZE::default();
				if !piece.ends_with('\n') {
					let units: Vec<u16> = piece.encode_utf16().collect();
					let _ = GetTextExtentPoint32W(dc, &units, &raw mut size);
				}
				positions.push((x - left) as f32);
				widths.push(size.cx as f32);
				right = x + size.cx;
			}
			next_top = top + font.tmHeight;
			run.area = Some(RECT { left, top, right, bottom: next_top });
			all.push(Some((positions, widths)));
		}
		SelectObject(dc, old);
		ReleaseDC(Some(hwnd), dc);
	}
	all
}

#[cfg(test)]
mod tests {
	use std::ops::Range;

	use windows::{
		Win32::UI::{
			Input::KeyboardAndMouse::{SetKeyboardState, VK_CONTROL, VK_RIGHT},
			WindowsAndMessaging::{
				CreateWindowExW, DestroyWindow, ES_AUTOVSCROLL, ES_MULTILINE, WINDOW_EX_STYLE, WINDOW_STYLE,
				WM_KEYDOWN, WS_POPUP,
			},
		},
		core::{HSTRING, w},
	};

	use super::{
		super::control::{read_lines, read_selection},
		*,
	};

	const fn wrong(range: Range<usize>) -> Mistake {
		Mistake { range, repeated: false, replacement: None }
	}

	fn units(text: &str) -> Vec<u16> {
		text.encode_utf16().collect()
	}

	#[test]
	fn runs_break_at_mistakes_and_lines() {
		let text = units("a wrod.\r\nb");
		let runs = build_runs(&text, &[0, 9], &[wrong(2..6)]);
		let shape: Vec<_> = runs.iter().map(|r| (r.text.as_str(), r.fault.is_some())).collect();
		assert_eq!(shape, [("a ", false), ("wrod", true), (".\r\n", false), ("b", false)]);
	}

	#[test]
	fn offsets_survive_a_round_trip() {
		let text = units("hi 😀 wrod\r\n");
		let runs = build_runs(&text, &[0, text.len()], &[wrong(6..10)]);
		for at in [0, 1, 2, 3, 5, 6, 9, 10, 12] {
			assert_eq!(offset_of(&runs, &locate(&runs, at)), Some(at), "offset {at}");
		}
	}

	#[test]
	fn a_repeated_word_is_no_misspelling() {
		let mistake = Mistake { range: 4..7, repeated: true, replacement: None };
		let runs = build_runs(&units("the the"), &[0], &[mistake]);
		assert_eq!(runs.iter().map(|r| r.fault).collect::<Vec<_>>(), [None, Some(Fault::Repeated)]);
	}

	#[test]
	fn long_lines_are_split() {
		let text = units(&"word ".repeat(200));
		let runs = build_runs(&text, &[0], &[]);
		assert!(runs.iter().all(|r| r.characters.len() <= MAX_RUN));
		assert_eq!(runs.iter().map(|r| r.characters.len()).sum::<usize>(), 1000);
	}

	/// Screen readers read the word at the caret after Ctrl+Right, so words have to start where
	/// the native control stops.
	#[test]
	fn words_start_where_the_native_control_stops() {
		let text = "one two,  three.\r\n\r\n  four don't end \r\nlast";
		let (hwnd, len) = unsafe {
			let style = WS_POPUP | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL) as u32);
			let text = HSTRING::from(text);
			let hwnd =
				CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), &text, style, 0, 0, 900, 300, None, None, None, None)
					.unwrap();
			(hwnd, text.len())
		};
		let mut keys = [0u8; 256];
		unsafe {
			keys[usize::from(VK_CONTROL.0)] = 0x80;
			SetKeyboardState(&keys).unwrap();
		}
		let mut stops = vec![0];
		loop {
			send(hwnd, WM_KEYDOWN, VK_RIGHT.0.into(), 1);
			let (at, _) = read_selection(hwnd);
			if at >= len || stops.last() == Some(&at) {
				break;
			}
			stops.push(at);
		}
		let text = units(text);
		let runs = build_runs(&text, &read_lines(hwnd, text.len()), &[]);
		unsafe { DestroyWindow(hwnd) }.unwrap();
		let ours: Vec<usize> =
			runs.iter().flat_map(|r| r.word_starts.iter().map(|&w| r.characters[usize::from(w)].start)).collect();
		let missed: Vec<_> = stops.iter().filter(|s| !ours.contains(s)).collect();
		assert!(missed.is_empty(), "native stops that start no word: {missed:?}");
		// AccessKit starts a word at every paragraph, even one the control skips the indent of.
		let extra: Vec<_> = ours.iter().filter(|&&o| !stops.contains(&o) && text[o - 1] != u16::from(b'\n')).collect();
		assert!(extra.is_empty(), "words the native control doesn't stop at: {extra:?}");
	}
}
