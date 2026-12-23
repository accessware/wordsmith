//! A native edit control under another window class name, with its own UI Automation text.
//!
//! NVDA never uses UI Automation for windows of the class "Edit", so the control is superclassed:
//! same window procedure, another name. Editing stays native, and after each message that can
//! change something the text, caret and mistakes are copied into an AccessKit tree.

use std::{cell::RefCell, ffi::c_void, ops::Range, sync::Once};

use accesskit::{
	Action, ActionData, ActionHandler, ActionRequest, ActivationHandler, Node, NodeId, Rect, Role, TextDirection,
	TextPosition, TextSelection, TreeId, TreeInfo, TreeUpdate,
};
use accesskit_windows::Adapter;
use unicode_segmentation::UnicodeSegmentation;
use windows::{
	Win32::{
		Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
		Graphics::Gdi::{
			DEFAULT_GUI_FONT, GetDC, GetStockObject, GetTextExtentPoint32W, GetTextMetricsW, HGDIOBJ, ReleaseDC,
			SelectObject, TEXTMETRICW,
		},
		System::{LibraryLoader::GetModuleHandleW, SystemServices::MK_LBUTTON, Threading::GetCurrentThreadId},
		UI::{
			Controls::{EM_GETLINECOUNT, EM_GETSEL, EM_LINEINDEX, EM_POSFROMCHAR, EM_REPLACESEL, EM_SCROLLCARET, EM_SETSEL},
			Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CAPITAL, VK_CONTROL, VK_INSERT, VK_SHIFT, VK_TAB},
			Shell::{DefSubclassProc, SetWindowSubclass},
			WindowsAndMessaging::*,
		},
	},
	core::{HSTRING, PCWSTR, w},
};

use crate::spell;

const CLASS: PCWSTR = w!("WordsmithEdit");
const ROOT: NodeId = NodeId(0);
/// AccessKit stores word starts as `u8`, so a run can't be longer.
const MAX_RUN: usize = 256;
/// Carries a boxed [`ActionRequest`] from UI Automation's threads to the window's.
const WM_ACTION: u32 = WM_APP + 0x53;

/// A character as the user moves over it. Offsets are in UTF-16 units, `bytes` in UTF-8.
#[derive(Clone, Debug)]
struct Character {
	start: usize,
	bytes: u8,
}

/// A stretch of one line that is either all misspelled or not at all.
#[derive(Clone, Debug)]
struct Run {
	id: NodeId,
	line: usize,
	start: usize,
	text: String,
	characters: Vec<Character>,
	word_starts: Vec<u8>,
	misspelled: bool,
}

struct State {
	adapter: Adapter,
	label: String,
	text: Vec<u16>,
	lines: Vec<usize>,
	anchor: usize,
	focus: usize,
	mistakes: Vec<Range<usize>>,
	/// Whether the last change was to the text, so the word at the caret may be unfinished.
	typing: bool,
	runs: Vec<Run>,
	tree: TreeUpdate,
}

thread_local! {
	/// The prototype has one control. Never borrow this while sending messages or raising events.
	static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

struct InitialTree(Option<TreeUpdate>);

impl ActivationHandler for InitialTree {
	fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
		self.0.take()
	}
}

struct Actions(isize);

impl ActionHandler for Actions {
	fn do_action(&mut self, request: ActionRequest) {
		let data = Box::into_raw(Box::new(request));
		let hwnd = HWND(self.0 as *mut c_void);
		if unsafe { PostMessageW(Some(hwnd), WM_ACTION, WPARAM(0), LPARAM(data as isize)) }.is_err() {
			drop(unsafe { Box::from_raw(data) });
		}
	}
}

fn native_proc() -> WNDPROC {
	static REGISTER: Once = Once::new();
	static mut NATIVE: WNDPROC = None;
	REGISTER.call_once(|| unsafe {
		let mut class = WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, ..Default::default() };
		GetClassInfoExW(None, w!("EDIT"), &mut class).expect("the edit class exists");
		NATIVE = class.lpfnWndProc;
		class.lpszClassName = CLASS;
		class.hInstance = GetModuleHandleW(None).unwrap().into();
		class.lpfnWndProc = Some(edit_proc);
		class.style &= !CS_GLOBALCLASS;
		assert_ne!(RegisterClassExW(&class), 0, "registering the class failed");
	});
	unsafe { NATIVE }
}

/// Creates the control filling `host`, which passes its focus and size on to it.
pub fn create(host: *mut c_void, label: &str, text: &str) -> HWND {
	native_proc();
	let host = HWND(host);
	unsafe {
		let style = WS_CHILD
			| WS_VISIBLE
			| WS_TABSTOP
			| WS_VSCROLL
			| WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32);
		let hwnd = CreateWindowExW(
			WS_EX_CLIENTEDGE,
			CLASS,
			&HSTRING::from(text),
			style,
			0,
			0,
			300,
			100,
			Some(host),
			None,
			Some(GetModuleHandleW(None).unwrap().into()),
			None,
		)
		.expect("creating the control failed");
		let font = GetStockObject(DEFAULT_GUI_FONT);
		SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
		let state = State {
			adapter: Adapter::new(hwnd, false, Actions(hwnd.0 as isize)),
			label: label.to_string(),
			text: Vec::new(),
			// Differs from any real value, so that the first refresh builds the tree.
			lines: Vec::new(),
			anchor: 0,
			focus: 0,
			mistakes: Vec::new(),
			typing: false,
			runs: Vec::new(),
			tree: TreeUpdate { nodes: Vec::new(), tree: None, tree_id: TreeId::ROOT, focus: ROOT },
		};
		STATE.with(|s| *s.borrow_mut() = Some(state));
		refresh(hwnd);
		STATE.with(|s| s.borrow_mut().as_mut().unwrap().typing = false);
		let _ = SetWindowSubclass(host, Some(host_proc), 1, hwnd.0 as usize);
		hwnd
	}
}

unsafe extern "system" fn host_proc(host: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, edit: usize) -> LRESULT {
	let result = unsafe { DefSubclassProc(host, msg, w, l) };
	let edit = HWND(edit as *mut c_void);
	unsafe {
		match msg {
			WM_SETFOCUS => {
				let _ = SetFocus(Some(edit));
			}
			WM_SIZE => {
				let mut area = RECT::default();
				let _ = GetClientRect(host, &mut area);
				let _ = MoveWindow(edit, 0, 0, area.right, area.bottom, true);
			}
			_ => {}
		}
	}
	result
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
	let native = || unsafe { CallWindowProcW(native_proc(), hwnd, msg, w, l) };
	match msg {
		WM_GETOBJECT => {
			let answer = STATE.with(|s| {
				let mut s = s.borrow_mut();
				let state = s.as_mut()?;
				let mut initial = InitialTree(Some(state.tree.clone()));
				state.adapter.handle_wm_getobject(w, l, &mut initial)
			});
			// Converted only now, since it can lead to another WM_GETOBJECT.
			answer.map_or_else(native, Into::into)
		}
		WM_ACTION => {
			let request = unsafe { Box::from_raw(l.0 as *mut ActionRequest) };
			perform(hwnd, *request);
			LRESULT(0)
		}
		// wxWidgets doesn't know this window, so Tab has to be moved on from here.
		WM_GETDLGCODE => LRESULT(native().0 | DLGC_WANTTAB as isize),
		WM_KEYDOWN if w.0 == usize::from(VK_TAB.0) => {
			unsafe {
				let back = GetKeyState(VK_SHIFT.0.into()) < 0;
				if let Ok(next) = GetNextDlgTabItem(GetAncestor(hwnd, GA_ROOT), Some(hwnd), back) {
					let _ = SetFocus(Some(next));
				}
			}
			LRESULT(0)
		}
		WM_CHAR if w.0 == usize::from(b'\t') => LRESULT(0),
		WM_SETFOCUS | WM_KILLFOCUS => {
			let result = native();
			let events = STATE
				.with(|s| s.borrow_mut().as_mut().and_then(|s| s.adapter.update_window_focus_state(msg == WM_SETFOCUS)));
			if let Some(events) = events {
				events.raise();
			}
			result
		}
		WM_NCDESTROY => {
			let state = STATE.with(|s| s.borrow_mut().take());
			drop(state);
			native()
		}
		_ => {
			if !may_change(msg) {
				return native();
			}
			let handle = || {
				let result = native();
				refresh(hwnd);
				result
			};
			if moves_caret(msg, w) { with_caret_away(hwnd, handle) } else { handle() }
		}
	}
}

/// Runs `handle` without the system reporting that this window's caret moved until it's done.
///
/// NVDA reads the caret as soon as Windows says it moved. The native control moves it before the
/// tree can be updated, so NVDA would read where it was before. The caret is lent to a hidden
/// window meanwhile: the control still puts it where it belongs, but NVDA ignores that window.
/// Hiding the caret isn't enough, since moves are reported for hidden ones too.
fn with_caret_away<R>(hwnd: HWND, handle: impl FnOnce() -> R) -> R {
	thread_local!(static KEEPER: HWND = unsafe {
		CreateWindowExW(
			WINDOW_EX_STYLE::default(),
			w!("STATIC"),
			None,
			WINDOW_STYLE::default(),
			0,
			0,
			0,
			0,
			Some(HWND_MESSAGE),
			None,
			None,
			None,
		)
	}
	.unwrap_or_default());
	let caret = || {
		let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
		let _ = unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut info) };
		(info.hwndCaret, info.rcCaret.right - info.rcCaret.left, info.rcCaret.bottom - info.rcCaret.top)
	};
	let give_to = |owner: HWND, width: i32, height: i32| unsafe {
		let mut at = POINT::default();
		let _ = GetCaretPos(&mut at);
		let _ = CreateCaret(owner, None, width, height);
		let _ = SetCaretPos(at.x, at.y);
	};
	let keeper = KEEPER.with(|k| *k);
	let (owner, width, height) = caret();
	if owner != hwnd || keeper.is_invalid() {
		return handle();
	}
	give_to(keeper, width, height);
	let result = handle();
	// Not if focus left meanwhile, which destroys the caret.
	if caret().0 == keeper {
		give_to(hwnd, width, height);
		let _ = unsafe { ShowCaret(Some(hwnd)) };
	}
	result
}

/// Whether a message can move the caret. Modifiers alone can't, and showing the caret anew each
/// time one is pressed would stop it blinking.
fn moves_caret(msg: u32, w: WPARAM) -> bool {
	match msg {
		WM_KEYDOWN => ![VK_SHIFT, VK_CONTROL, VK_CAPITAL, VK_INSERT].iter().any(|k| usize::from(k.0) == w.0),
		WM_MOUSEMOVE => w.0 & MK_LBUTTON.0 as usize != 0,
		WM_KEYUP | WM_SETFONT | WM_COMMAND => false,
		_ => true,
	}
}

const fn may_change(msg: u32) -> bool {
	matches!(
		msg,
		WM_CHAR
			| WM_KEYDOWN | WM_KEYUP
			| WM_LBUTTONDOWN | WM_LBUTTONUP
			| WM_LBUTTONDBLCLK
			| WM_MOUSEMOVE | WM_SETTEXT
			| WM_CUT | WM_PASTE
			| WM_CLEAR | WM_UNDO
			| WM_SIZE | WM_SETFONT
			| WM_VSCROLL | WM_MOUSEWHEEL
			| WM_IME_COMPOSITION
			| WM_IME_ENDCOMPOSITION
			| WM_IME_CHAR
			| WM_COMMAND
			| EM_SETSEL | EM_REPLACESEL
	)
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
	unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))) }.0
}

fn read_text(hwnd: HWND) -> Vec<u16> {
	unsafe {
		let mut text = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
		let len = GetWindowTextW(hwnd, &mut text).max(0) as usize;
		text.truncate(len);
		text
	}
}

fn read_selection(hwnd: HWND) -> (usize, usize) {
	let (mut start, mut end) = (0u32, 0u32);
	send(hwnd, EM_GETSEL, &raw mut start as usize, &raw mut end as isize);
	(start as usize, end as usize)
}

/// Where each visual line starts, wrapped ones included.
fn read_lines(hwnd: HWND, len: usize) -> Vec<usize> {
	let count = send(hwnd, EM_GETLINECOUNT, 0, 0).max(1) as usize;
	let mut lines: Vec<usize> = (0..count).map(|i| (send(hwnd, EM_LINEINDEX, i, 0).max(0) as usize).min(len)).collect();
	lines[0] = 0;
	lines.dedup();
	lines
}

/// The edit control only gives the ends of the selection in order, so which one moves is worked
/// out from where the selection was before.
const fn orient(start: usize, end: usize, old_anchor: usize) -> (usize, usize) {
	if old_anchor == end { (end, start) } else { (start, end) }
}

/// Copies whatever changed in the control into the accessibility tree.
fn refresh(hwnd: HWND) {
	let Some((old_text, old_lines, old_anchor, old_focus)) =
		STATE.with(|s| s.borrow().as_ref().map(|s| (s.text.clone(), s.lines.clone(), s.anchor, s.focus)))
	else {
		return;
	};
	let mut text = read_text(hwnd);
	let text_changed = text != old_text;
	let mut mistakes = None;
	if text_changed {
		// The checker can pump messages, so the text may have changed again by the time it's done.
		loop {
			mistakes = Some(spell::check(&text));
			let now = read_text(hwnd);
			if now == text {
				break;
			}
			text = now;
		}
	}
	let lines = read_lines(hwnd, text.len());
	let (start, end) = read_selection(hwnd);
	let (anchor, focus) = orient(start, end, old_anchor);
	let moved = (anchor, focus) != (old_anchor, old_focus);
	if !text_changed && !moved && lines == old_lines {
		return;
	}
	let Some((label, mistakes, typing)) = STATE.with(|s| {
		let mut s = s.borrow_mut();
		let s = s.as_mut()?;
		if let Some(mistakes) = mistakes {
			s.mistakes = mistakes;
		}
		s.typing = text_changed || (s.typing && !moved);
		Some((s.label.clone(), s.mistakes.clone(), s.typing))
	}) else {
		return;
	};
	// A word that is still being typed isn't wrong yet.
	let mistakes: Vec<_> = mistakes.into_iter().filter(|m| !(typing && m.end == focus)).collect();
	let runs = build_runs(&text, &lines, &mistakes);
	let tree = build_tree(hwnd, &label, &runs, anchor, focus);
	let events = STATE.with(|s| {
		let mut s = s.borrow_mut();
		let s = s.as_mut()?;
		(s.text, s.lines, s.anchor, s.focus, s.runs) = (text, lines, anchor, focus, runs);
		s.tree = tree.clone();
		s.adapter.update_if_active(|| tree)
	});
	if let Some(events) = events {
		events.raise();
	}
}

fn is_space(character: &str) -> bool {
	character.chars().all(char::is_whitespace)
}

fn build_runs(text: &[u16], lines: &[usize], mistakes: &[Range<usize>]) -> Vec<Run> {
	let mistake_at = |at: usize| mistakes.iter().position(|m| m.contains(&at));
	let mut runs: Vec<Run> = Vec::new();
	// What came before the character at hand: nothing or a line break, or a space.
	let (mut fresh, mut after_space) = (true, false);
	for (line, &line_start) in lines.iter().enumerate() {
		let line_end = lines.get(line + 1).copied().unwrap_or(text.len());
		let line_text = String::from_utf16_lossy(&text[line_start..line_end]);
		let new_run = |segment: usize, start: usize, misspelled: bool| Run {
			id: NodeId(((line as u64 + 1) << 20) | segment as u64),
			line,
			start,
			text: String::new(),
			characters: Vec::new(),
			word_starts: Vec::new(),
			misspelled,
		};
		let (mut at, mut segment) = (line_start, 0);
		let mut mistake = mistake_at(at);
		let mut run = new_run(segment, at, mistake.is_some());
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
					runs.push(std::mem::replace(&mut run, new_run(segment, at, here.is_some())));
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
fn offset_of(runs: &[Run], position: &TextPosition) -> Option<usize> {
	let run = runs.iter().find(|r| r.id == position.node)?;
	let end = run.start + run.text.encode_utf16().count();
	Some(run.characters.get(position.character_index).map_or(end, |c| c.start))
}

fn build_tree(hwnd: HWND, label: &str, runs: &[Run], anchor: usize, focus: usize) -> TreeUpdate {
	let mut root = Node::new(Role::MultilineTextInput);
	root.set_label(label);
	root.set_children(runs.iter().map(|r| r.id).collect::<Vec<_>>());
	root.set_text_selection(TextSelection { anchor: locate(runs, anchor), focus: locate(runs, focus) });
	root.add_action(Action::Focus);
	root.add_action(Action::SetTextSelection);
	root.add_action(Action::ReplaceSelectedText);
	let mut area = RECT::default();
	let _ = unsafe { GetClientRect(hwnd, &mut area) };
	root.set_bounds(Rect { x0: 0.0, y0: 0.0, x1: area.right.into(), y1: area.bottom.into() });
	let mut nodes = vec![(ROOT, root)];
	unsafe {
		let dc = GetDC(Some(hwnd));
		let old = SelectObject(dc, HGDIOBJ(send(hwnd, WM_GETFONT, 0, 0) as *mut c_void));
		let mut metrics = TEXTMETRICW::default();
		let _ = GetTextMetricsW(dc, &mut metrics);
		let height = metrics.tmHeight;
		let mut next_top = 0;
		for (i, run) in runs.iter().enumerate() {
			let mut node = Node::new(Role::TextRun);
			node.set_value(run.text.as_str());
			node.set_character_lengths(run.characters.iter().map(|c| c.bytes).collect::<Vec<_>>());
			node.set_word_starts(run.word_starts.clone());
			node.set_text_direction(TextDirection::LeftToRight);
			if run.misspelled {
				node.set_is_spelling_error();
			}
			if let Some(previous) = i.checked_sub(1).map(|i| &runs[i]).filter(|r| r.line == run.line) {
				node.set_previous_on_line(previous.id);
			}
			if let Some(next) = runs.get(i + 1).filter(|r| r.line == run.line) {
				node.set_next_on_line(next.id);
			}
			// Two signed 16-bit coordinates packed together, or -1 past the end.
			let place = |at: usize| match send(hwnd, EM_POSFROMCHAR, at, 0) {
				-1 => None,
				packed => Some((i32::from(packed as i16), i32::from((packed >> 16) as i16))),
			};
			let (left, top) = place(run.start).unwrap_or((1, next_top));
			let mut positions = Vec::with_capacity(run.characters.len());
			let mut widths = Vec::with_capacity(run.characters.len());
			let mut right = left;
			let mut from = 0;
			for character in &run.characters {
				let piece = &run.text[from..from + usize::from(character.bytes)];
				from += piece.len();
				let x = place(character.start).map_or(right, |(x, _)| x);
				let mut size = SIZE::default();
				if !piece.ends_with('\n') {
					let units: Vec<u16> = piece.encode_utf16().collect();
					let _ = GetTextExtentPoint32W(dc, &units, &mut size);
				}
				positions.push((x - left) as f32);
				widths.push(size.cx as f32);
				right = x + size.cx;
			}
			node.set_character_positions(positions);
			node.set_character_widths(widths);
			node.set_bounds(Rect { x0: left.into(), y0: top.into(), x1: right.into(), y1: (top + height).into() });
			next_top = top + height;
			nodes.push((run.id, node));
		}
		SelectObject(dc, old);
		ReleaseDC(Some(hwnd), dc);
	}
	TreeUpdate { nodes, tree: Some(TreeInfo::new(ROOT)), tree_id: TreeId::ROOT, focus: ROOT }
}

/// Does what a screen reader asked for.
fn perform(hwnd: HWND, request: ActionRequest) {
	match (request.action, request.data) {
		(Action::Focus, _) => {
			let _ = unsafe { SetFocus(Some(hwnd)) };
		}
		(Action::SetTextSelection, Some(ActionData::SetTextSelection(selection))) => {
			let ends = STATE.with(|s| {
				let s = s.borrow();
				let runs = &s.as_ref()?.runs;
				Some((offset_of(runs, &selection.anchor)?, offset_of(runs, &selection.focus)?))
			});
			if let Some((anchor, focus)) = ends {
				send(hwnd, EM_SETSEL, anchor, focus as isize);
				send(hwnd, EM_SCROLLCARET, 0, 0);
			}
		}
		(Action::ReplaceSelectedText, Some(ActionData::Value(value))) => {
			let value = HSTRING::from(&*value);
			send(hwnd, EM_REPLACESEL, 1, value.as_ptr() as isize);
		}
		_ => {}
	}
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init, reason = "a list with one mistake")]
mod tests {
	use windows::Win32::UI::Input::KeyboardAndMouse::{SetKeyboardState, VK_RIGHT};

	use super::*;

	fn units(text: &str) -> Vec<u16> {
		text.encode_utf16().collect()
	}

	#[test]
	fn runs_break_at_mistakes_and_lines() {
		let text = units("a wrod.\r\nb");
		let runs = build_runs(&text, &[0, 9], &[2..6]);
		let shape: Vec<_> = runs.iter().map(|r| (r.text.as_str(), r.misspelled)).collect();
		assert_eq!(shape, [("a ", false), ("wrod", true), (".\r\n", false), ("b", false)]);
	}

	#[test]
	fn offsets_survive_a_round_trip() {
		let text = units("hi 😀 wrod\r\n");
		let runs = build_runs(&text, &[0, text.len()], &[6..10]);
		for at in [0, 1, 2, 3, 5, 6, 9, 10, 12] {
			assert_eq!(offset_of(&runs, &locate(&runs, at)), Some(at), "offset {at}");
		}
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
				CreateWindowExW(Default::default(), w!("EDIT"), &text, style, 0, 0, 900, 300, None, None, None, None)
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
		let ours: Vec<usize> =
			runs.iter().flat_map(|r| r.word_starts.iter().map(|&w| r.characters[usize::from(w)].start)).collect();
		let missed: Vec<_> = stops.iter().filter(|s| !ours.contains(s)).collect();
		assert!(missed.is_empty(), "native stops that start no word: {missed:?}");
		// AccessKit starts a word at every paragraph, even one the control skips the indent of.
		let extra: Vec<_> = ours.iter().filter(|&&o| !stops.contains(&o) && text[o - 1] != u16::from(b'\n')).collect();
		assert!(extra.is_empty(), "words the native control doesn't stop at: {extra:?}");
	}
}
