//! The native edit control under another window class name, with its own UI Automation text.
//!
//! NVDA never uses UI Automation for windows of the class "Edit", so the control is superclassed:
//! same window procedure, another name. Editing stays native, and after each message that can
//! change something the text, caret and mistakes are copied into an `AccessKit` tree.

use std::{
	cell::{Cell, RefCell},
	collections::HashMap,
	ffi::c_void,
	mem,
	rc::Rc,
	sync::{Arc, Mutex, OnceLock, PoisonError},
};

use accesskit::{Action, ActionData, ActionHandler, ActionRequest, ActivationHandler, TreeUpdate};
use accesskit_windows::Adapter;
use windows::{
	Win32::{
		Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
		Graphics::Gdi::{
			CreateFontIndirectW, CreatePen, DeleteObject, ExcludeClipRect, GetDC, HFONT, HGDIOBJ, IntersectClipRect,
			InvalidateRect, PS_SOLID, Polyline, ReleaseDC, SelectObject,
		},
		System::{LibraryLoader::GetModuleHandleW, SystemServices::MK_LBUTTON, Threading::GetCurrentThreadId},
		UI::{
			Controls::{
				EM_GETFIRSTVISIBLELINE, EM_GETLINECOUNT, EM_GETRECT, EM_GETSEL, EM_LINEINDEX, EM_REPLACESEL,
				EM_SCROLLCARET, EM_SETLIMITTEXT, EM_SETSEL,
			},
			Input::KeyboardAndMouse::{
				EnableWindow, GetFocus, GetKeyState, IsWindowEnabled, SetFocus, VK_CONTROL, VK_DELETE, VK_DOWN,
				VK_MENU, VK_PRIOR, VK_RETURN, VK_SHIFT, VK_TAB,
			},
			Shell::{DefSubclassProc, SetWindowSubclass},
			WindowsAndMessaging::{
				CS_GLOBALCLASS, CallWindowProcW, CreateCaret, CreateWindowExW, DLGC_WANTALLKEYS, DLGC_WANTTAB,
				ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_WANTRETURN, GA_ROOT, GUITHREADINFO, GetAncestor,
				GetCaretPos, GetClassInfoExW, GetClientRect, GetGUIThreadInfo, GetNextDlgTabItem, GetWindowTextLengthW,
				GetWindowTextW, HWND_MESSAGE, IsDialogMessageW, MSG, MoveWindow, NONCLIENTMETRICSW, PostMessageW,
				RegisterClassExW, SPI_GETNONCLIENTMETRICS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW,
				SetCaretPos, SetWindowTextW, ShowCaret, SystemParametersInfoW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
				WM_CHAR, WM_CLEAR, WM_COMMAND, WM_CONTEXTMENU, WM_CUT, WM_ENABLE, WM_ENTERMENULOOP, WM_EXITMENULOOP,
				WM_GETDLGCODE, WM_GETOBJECT, WM_HSCROLL, WM_IME_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
				WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
				WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_PASTE, WM_SETFOCUS, WM_SETFONT, WM_SETTEXT, WM_SIZE,
				WM_SYSCHAR, WM_UNDO, WM_VSCROLL, WNDCLASSEXW, WNDPROC, WS_CHILD, WS_EX_CLIENTEDGE, WS_TABSTOP,
				WS_VISIBLE, WS_VSCROLL,
			},
		},
	},
	core::{HSTRING, PCWSTR, w},
};

use super::{
	checker::{self, Mistake},
	menu,
	text::{self, Run},
};

const CLASS: PCWSTR = w!("WordsmithEdit");
/// Says that a screen reader asked for something, from UI Automation's threads to the window's.
const WM_ACTION: u32 = WM_APP + 0x53;
/// Checks the spelling again, after it couldn't be checked at once.
const WM_CHECK: u32 = WM_APP + 0x54;
/// What Ctrl+A types.
const SELECT_ALL: usize = 1;

/// What the tree was last built from. When none of it changes, neither does the tree.
#[derive(Clone, Default, PartialEq)]
struct Snapshot {
	text: Vec<u16>,
	/// Where each visual line starts.
	lines: Vec<usize>,
	/// The end of the selection that stays put, and the one that moves.
	selection: (usize, usize),
	/// The first line in view, or in a box with one line, the first character.
	scrolled: usize,
	size: (i32, i32),
	enabled: bool,
}

type Requests = Arc<Mutex<Vec<ActionRequest>>>;

#[allow(clippy::struct_excessive_bools, reason = "they have nothing to do with each other")]
struct State {
	adapter: Adapter,
	requests: Requests,
	label: String,
	/// The font made for the box, to be deleted with it.
	font: HFONT,
	multiline: bool,
	/// What the app does when the text changes.
	changed: Option<Rc<dyn Fn()>>,
	/// What it does on Enter, and whether that was all the key was for.
	enter: Option<Rc<dyn Fn() -> bool>>,
	/// Set while the text is changed without telling the app.
	quiet: bool,
	/// Whether the character that Enter is about to type was used up along with the key.
	drop_enter: bool,
	seen: Snapshot,
	mistakes: Vec<Mistake>,
	/// Whether the last change was to the text, so the word at the caret may be unfinished.
	typing: bool,
	runs: Vec<Run>,
	tree: Option<TreeUpdate>,
}

thread_local! {
	/// Whether the window is being searched for the control that an Alt key belongs to.
	static FINDING_KEY: Cell<bool> = const { Cell::new(false) };
	/// Every open box, by window handle.
	static STATES: RefCell<HashMap<isize, State>> = RefCell::new(HashMap::new());
}

/// Runs `f` on a box's state. Never send messages or raise events in it: they can lead back here.
fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut State) -> R) -> Option<R> {
	STATES.with(|s| s.borrow_mut().get_mut(&(hwnd.0 as isize)).map(f))
}

struct InitialTree(Option<TreeUpdate>);

impl ActivationHandler for InitialTree {
	fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
		self.0.take()
	}
}

struct Actions {
	hwnd: isize,
	requests: Requests,
}

impl ActionHandler for Actions {
	fn do_action(&mut self, request: ActionRequest) {
		self.requests.lock().unwrap_or_else(PoisonError::into_inner).push(request);
		let _ = unsafe { PostMessageW(Some(HWND(self.hwnd as *mut c_void)), WM_ACTION, WPARAM(0), LPARAM(0)) };
	}
}

/// The window procedure of the ordinary edit control. Registers our class the first time.
fn native_proc() -> WNDPROC {
	static NATIVE: OnceLock<WNDPROC> = OnceLock::new();
	*NATIVE.get_or_init(|| unsafe {
		let mut class = WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, ..Default::default() };
		GetClassInfoExW(None, w!("EDIT"), &raw mut class).expect("Windows has an edit control");
		let native = class.lpfnWndProc;
		class.lpszClassName = CLASS;
		class.hInstance = GetModuleHandleW(None).expect("the program has a module").into();
		class.lpfnWndProc = Some(edit_proc);
		class.style &= !CS_GLOBALCLASS;
		assert_ne!(RegisterClassExW(&raw const class), 0, "registering the text box class failed");
		native
	})
}

/// The font Windows uses for text in dialogs.
fn message_font() -> HFONT {
	let mut metrics = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
	unsafe {
		let _ = SystemParametersInfoW(
			SPI_GETNONCLIENTMETRICS,
			metrics.cbSize,
			Some((&raw mut metrics).cast()),
			SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
		);
		CreateFontIndirectW(&raw const metrics.lfMessageFont)
	}
}

/// A handle to a box, which may be gone.
#[derive(Clone, Copy)]
pub struct Control(HWND);

impl Control {
	/// Creates the box filling `host`, which passes its focus and size on to it.
	pub fn new(host: *mut c_void, label: &str, multiline: bool) -> Self {
		native_proc();
		let host = HWND(host);
		let kind = if multiline {
			WS_VSCROLL | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32)
		} else {
			WINDOW_STYLE(ES_AUTOHSCROLL as u32)
		};
		let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | kind;
		unsafe {
			let module = GetModuleHandleW(None).expect("the program has a module").into();
			let hwnd =
				CreateWindowExW(WS_EX_CLIENTEDGE, CLASS, None, style, 0, 0, 0, 0, Some(host), None, Some(module), None)
					.expect("creating the text box failed");
			let font = message_font();
			send(hwnd, WM_SETFONT, font.0 as usize, 0);
			// Otherwise it stops at 30,000 characters.
			send(hwnd, EM_SETLIMITTEXT, 0, 0);
			let requests = Requests::default();
			let actions = Actions { hwnd: hwnd.0 as isize, requests: Arc::clone(&requests) };
			let state = State {
				adapter: Adapter::new(hwnd, false, actions),
				requests,
				label: label.to_string(),
				font,
				multiline,
				changed: None,
				enter: None,
				quiet: false,
				drop_enter: false,
				seen: Snapshot::default(),
				mistakes: Vec::new(),
				typing: false,
				runs: Vec::new(),
				tree: None,
			};
			STATES.with(|s| s.borrow_mut().insert(hwnd.0 as isize, state));
			refresh(hwnd, false);
			let _ = SetWindowSubclass(host, Some(host_proc), 1, hwnd.0 as usize);
			Self(hwnd)
		}
	}

	/// Whether the box is still there. A handle can be reused by another window, so the state counts.
	fn is_open(self) -> bool {
		with_state(self.0, |_| ()).is_some()
	}

	pub fn text(self) -> Vec<u16> {
		if self.is_open() { read_text(self.0) } else { Vec::new() }
	}

	pub fn set_text(self, text: &str) {
		if self.is_open() {
			let _ = unsafe { SetWindowTextW(self.0, &HSTRING::from(text)) };
		}
	}

	/// The end of the selection that moves.
	pub fn caret(self) -> usize {
		with_state(self.0, |s| s.seen.selection.1).unwrap_or(0)
	}

	pub fn replace(self, start: usize, end: usize, with: &str) {
		if self.is_open() {
			replace(self.0, start, end, with);
			send(self.0, EM_SCROLLCARET, 0, 0);
		}
	}

	pub fn set_focus(self) {
		if self.is_open() {
			let _ = unsafe { SetFocus(Some(self.0)) };
		}
	}

	pub fn has_focus(self) -> bool {
		self.is_open() && unsafe { GetFocus() } == self.0
	}

	pub fn on_text_changed(self, changed: impl Fn() + 'static) {
		let old = with_state(self.0, |s| s.changed.replace(Rc::new(changed)));
		// Dropped out here, in case what it holds sends messages as it goes.
		drop(old);
	}

	pub fn on_enter(self, enter: impl Fn() -> bool + 'static) {
		let old = with_state(self.0, |s| s.enter.replace(Rc::new(enter)));
		drop(old);
	}

	/// Runs `f` without the app being told that the text changed.
	pub fn quietly(self, f: impl FnOnce()) {
		let before = with_state(self.0, |s| mem::replace(&mut s.quiet, true));
		f();
		with_state(self.0, |s| s.quiet = before.unwrap_or(false));
	}

	/// Moves the caret, selecting nothing.
	pub fn set_caret(self, at: usize) {
		if self.is_open() {
			send(self.0, EM_SETSEL, at, at as isize);
			send(self.0, EM_SCROLLCARET, 0, 0);
		}
	}
}

/// Checks every box again, after the settings or the dictionary changed.
pub fn check_all_again() {
	let open: Vec<isize> = STATES.with(|s| s.borrow().keys().copied().collect());
	for hwnd in open {
		refresh(HWND(hwnd as *mut c_void), true);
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
				let _ = GetClientRect(host, &raw mut area);
				let _ = MoveWindow(edit, 0, 0, area.right, area.bottom, true);
			}
			WM_ENABLE => {
				let _ = EnableWindow(edit, w.0 != 0);
			}
			_ => {}
		}
	}
	result
}

/// Tells screen readers whether the box has the focus.
fn update_focus(hwnd: HWND, focused: bool) {
	let events = with_state(hwnd, |s| s.adapter.update_window_focus_state(focused)).flatten();
	if let Some(events) = events {
		events.raise();
	}
}

/// Whether the app had a use for Enter, pressed without modifiers.
fn enter_used(hwnd: HWND) -> bool {
	let enter = with_state(hwnd, |s| {
		s.drop_enter = false;
		s.enter.clone()
	});
	let held = [VK_SHIFT, VK_CONTROL, VK_MENU].iter().any(|key| unsafe { GetKeyState(key.0.into()) } < 0);
	!held && enter.flatten().is_some_and(|enter| enter())
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
	let native = || unsafe { CallWindowProcW(native_proc(), hwnd, msg, w, l) };
	match msg {
		WM_GETOBJECT => {
			let answer = with_state(hwnd, |s| {
				let mut initial = InitialTree(s.tree.clone());
				s.adapter.handle_wm_getobject(w, l, &mut initial)
			})
			.flatten();
			// Converted only now, since it can lead to another WM_GETOBJECT.
			answer.map_or_else(native, Into::into)
		}
		WM_ACTION => {
			let requests = with_state(hwnd, |s| Arc::clone(&s.requests));
			let requests = requests.map(|r| mem::take(&mut *r.lock().unwrap_or_else(PoisonError::into_inner)));
			for request in requests.unwrap_or_default() {
				perform(hwnd, request);
			}
			LRESULT(0)
		}
		WM_CHECK => {
			refresh(hwnd, true);
			LRESULT(0)
		}
		// Shift+F10, the Applications key and right-clicks all end up here.
		WM_CONTEXTMENU => {
			// Both -1 from the keyboard.
			let at =
				(l.0 as u32 != u32::MAX).then(|| POINT { x: i32::from(l.0 as i16), y: i32::from((l.0 >> 16) as i16) });
			menu::show(hwnd, at);
			LRESULT(0)
		}
		// wxWidgets doesn't know this window, so Tab has to be moved on from here.
		// Enter would press the default button from a box with one line, before getting here.
		WM_GETDLGCODE => {
			let enter = with_state(hwnd, |s| s.enter.is_some()).unwrap_or(false);
			let wanted = if enter { DLGC_WANTTAB | DLGC_WANTALLKEYS } else { DLGC_WANTTAB };
			LRESULT(native().0 | wanted as isize)
		}
		WM_KEYDOWN if w.0 == usize::from(VK_TAB.0) => {
			unsafe {
				let back = GetKeyState(VK_SHIFT.0.into()) < 0;
				if let Ok(next) = GetNextDlgTabItem(GetAncestor(hwnd, GA_ROOT), Some(hwnd), back) {
					let _ = SetFocus(Some(next));
				}
			}
			LRESULT(0)
		}
		// An input method that uses Enter for itself sends another key instead.
		WM_KEYDOWN if w.0 == usize::from(VK_RETURN.0) && enter_used(hwnd) => {
			with_state(hwnd, |s| s.drop_enter = true);
			LRESULT(0)
		}
		// Alt and a letter. wxWidgets only looks for it next to this control, where nothing is. A
		// space opens the window's own menu.
		WM_SYSCHAR if w.0 != usize::from(b' ') && !FINDING_KEY.replace(true) => {
			let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
			let message = MSG { hwnd, message: msg, wParam: w, lParam: l, ..Default::default() };
			// Sends the message back here if nothing in the window has that key.
			let handled = unsafe { IsDialogMessageW(root, &raw const message) }.as_bool();
			FINDING_KEY.set(false);
			if handled { LRESULT(0) } else { native() }
		}
		WM_CHAR if w.0 == usize::from(b'\t') => LRESULT(0),
		WM_CHAR if w.0 == usize::from(b'\r') && with_state(hwnd, |s| mem::take(&mut s.drop_enter)) == Some(true) => {
			LRESULT(0)
		}
		WM_CHAR if w.0 == SELECT_ALL => {
			send(hwnd, EM_SETSEL, 0, -1);
			LRESULT(0)
		}
		WM_SETFOCUS | WM_KILLFOCUS => {
			let result = native();
			update_focus(hwnd, msg == WM_SETFOCUS);
			result
		}
		WM_ENTERMENULOOP | WM_EXITMENULOOP => {
			let result = native();
			update_focus(hwnd, msg == WM_EXITMENULOOP && unsafe { GetFocus() } == hwnd);
			result
		}
		WM_PAINT => {
			let result = native();
			underline(hwnd);
			result
		}
		WM_NCDESTROY => {
			let state = STATES.with(|s| s.borrow_mut().remove(&(hwnd.0 as isize)));
			let result = native();
			if let Some(state) = state {
				let _ = unsafe { DeleteObject(HGDIOBJ(state.font.0)) };
			}
			result
		}
		_ => {
			if !may_change(msg) {
				return native();
			}
			let handle = || {
				let result = native();
				refresh(hwnd, false);
				// The control draws some changes at once, over the lines under words.
				if !matches!(msg, WM_MOUSEMOVE | WM_KEYUP) {
					underline(hwnd);
				}
				result
			};
			if moves_caret(msg, w) { with_caret_away(hwnd, handle) } else { handle() }
		}
	}
}

/// The window that has the thread's caret, and where the caret is in it.
fn caret() -> (HWND, RECT) {
	let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
	let _ = unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &raw mut info) };
	(info.hwndCaret, info.rcCaret)
}

/// The point just under the caret, or the top left corner if the caret is out of view.
pub fn caret_bottom(hwnd: HWND) -> POINT {
	let mut inside = RECT::default();
	let _ = unsafe { GetClientRect(hwnd, &raw mut inside) };
	let (owner, area) = caret();
	let in_view = owner == hwnd && (0..inside.right).contains(&area.left) && (0..inside.bottom).contains(&area.top);
	if in_view { POINT { x: area.left, y: area.bottom } } else { POINT::default() }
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
	let give_to = |owner: HWND, width: i32, height: i32| unsafe {
		let mut at = POINT::default();
		let _ = GetCaretPos(&raw mut at);
		let _ = CreateCaret(owner, None, width, height);
		let _ = SetCaretPos(at.x, at.y);
	};
	let keeper = KEEPER.with(|k| *k);
	let (owner, area) = caret();
	let (width, height) = (area.right - area.left, area.bottom - area.top);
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

/// Whether a message can move the caret. Of the keys, only those the control acts on at once: the
/// rest do nothing until the character they type comes, and saying the caret moved before then
/// would have it read too early.
fn moves_caret(msg: u32, w: WPARAM) -> bool {
	match msg {
		WM_KEYDOWN => (VK_PRIOR.0..=VK_DOWN.0).contains(&(w.0 as u16)) || w.0 == usize::from(VK_DELETE.0),
		WM_MOUSEMOVE => w.0 & MK_LBUTTON.0 as usize != 0,
		WM_KEYUP | WM_SETFONT | WM_COMMAND | WM_ENABLE | WM_VSCROLL | WM_HSCROLL => false,
		_ => true,
	}
}

const fn may_change(msg: u32) -> bool {
	matches!(
		msg,
		WM_CHAR
			| WM_KEYDOWN
			| WM_KEYUP
			| WM_LBUTTONDOWN
			| WM_LBUTTONUP
			| WM_LBUTTONDBLCLK
			| WM_MOUSEMOVE
			| WM_SETTEXT
			| WM_CUT
			| WM_PASTE
			| WM_CLEAR
			| WM_UNDO
			| WM_SIZE
			| WM_SETFONT
			| WM_VSCROLL
			| WM_HSCROLL
			| WM_MOUSEWHEEL
			| WM_IME_COMPOSITION
			| WM_IME_ENDCOMPOSITION
			| WM_IME_CHAR
			| WM_COMMAND
			| WM_ENABLE
			| EM_SETSEL
			| EM_REPLACESEL
	)
}

pub fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
	unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))) }.0
}

pub fn read_text(hwnd: HWND) -> Vec<u16> {
	unsafe {
		let mut text = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
		let len = GetWindowTextW(hwnd, &mut text).max(0) as usize;
		text.truncate(len);
		text
	}
}

pub fn read_selection(hwnd: HWND) -> (usize, usize) {
	let (mut start, mut end) = (0u32, 0u32);
	send(hwnd, EM_GETSEL, &raw mut start as usize, &raw mut end as isize);
	(start as usize, end as usize)
}

/// Where each visual line starts, wrapped ones included.
pub fn read_lines(hwnd: HWND, len: usize) -> Vec<usize> {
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

/// Copies whatever changed in the control into the accessibility tree. With `again`, the spelling
/// is checked even if the text is the same.
fn refresh(hwnd: HWND, again: bool) {
	let Some(old) = with_state(hwnd, |s| s.seen.clone()) else { return };
	let mut text = read_text(hwnd);
	let text_changed = text != old.text;
	let mut mistakes = None;
	if text_changed || again {
		// The checker can pump messages, so the text may have changed again by the time it's done.
		loop {
			let found = checker::check(&text);
			// Only one more try, so that a broken checker isn't asked forever.
			if found.is_none() && !again {
				let _ = unsafe { PostMessageW(Some(hwnd), WM_CHECK, WPARAM(0), LPARAM(0)) };
			}
			mistakes = Some(found.unwrap_or_default());
			let now = read_text(hwnd);
			if now == text {
				break;
			}
			text = now;
		}
	}
	let (start, end) = read_selection(hwnd);
	let mut area = RECT::default();
	let _ = unsafe { GetClientRect(hwnd, &raw mut area) };
	let new = Snapshot {
		lines: read_lines(hwnd, text.len()),
		text,
		selection: orient(start, end, old.selection.0),
		scrolled: send(hwnd, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize,
		size: (area.right, area.bottom),
		enabled: unsafe { IsWindowEnabled(hwnd) }.as_bool(),
	};
	let first = with_state(hwnd, |s| s.tree.is_none()).unwrap_or(false);
	if new == old && !again && !first {
		return;
	}
	let moved = new.selection != old.selection;
	let Some((label, multiline, mistakes, typing)) = with_state(hwnd, |s| {
		if let Some(mistakes) = mistakes {
			s.mistakes = mistakes;
		}
		s.typing = text_changed || (s.typing && !moved);
		(s.label.clone(), s.multiline, s.mistakes.clone(), s.typing)
	}) else {
		return;
	};
	// A word that is still being typed isn't wrong yet. Undoing leaves the word selected instead.
	let (anchor, caret) = new.selection;
	let unfinished = (typing && anchor == caret).then_some(caret);
	let shown: Vec<_> = mistakes.into_iter().filter(|m| Some(m.range.end) != unfinished).collect();
	let mut runs = text::build_runs(&new.text, &new.lines, &shown);
	let about = text::About {
		label: &label,
		multiline,
		enabled: new.enabled,
		first_line: if multiline { new.scrolled } else { 0 },
		selection: new.selection,
	};
	let tree = text::build_tree(hwnd, &about, &mut runs);
	let Some((events, redraw, changed)) = with_state(hwnd, |s| {
		let lines = |runs: &[Run]| runs.iter().filter(|r| r.fault.is_some()).map(|r| r.area).collect::<Vec<_>>();
		let redraw = lines(&s.runs) != lines(&runs);
		(s.seen, s.runs) = (new, runs);
		s.tree = Some(tree.clone());
		(s.adapter.update_if_active(|| tree), redraw, s.changed.clone().filter(|_| text_changed && !s.quiet))
	}) else {
		return;
	};
	if redraw {
		// Clears the lines under words that are right now, or have moved.
		let _ = unsafe { InvalidateRect(Some(hwnd), None, true) };
	}
	if let Some(events) = events {
		events.raise();
	}
	if let Some(changed) = changed {
		changed();
	}
}

/// Draws a wavy line under each mistake in view: red for spelling, blue for repeated words.
fn underline(hwnd: HWND) {
	let faults = with_state(hwnd, |s| s.runs.iter().filter_map(|r| r.fault.zip(r.area)).collect::<Vec<_>>());
	let faults = faults.unwrap_or_default();
	if faults.is_empty() {
		return;
	}
	unsafe {
		let mut inside = RECT::default();
		send(hwnd, EM_GETRECT, 0, &raw mut inside as isize);
		let dc = GetDC(Some(hwnd));
		IntersectClipRect(dc, inside.left, inside.top, inside.right, inside.bottom);
		// Drawing under a caret in view would leave a mark where it was.
		let (owner, caret) = caret();
		if owner == hwnd {
			ExcludeClipRect(dc, caret.left, caret.top, caret.right, caret.bottom);
		}
		for (fault, area) in faults {
			let color = if fault == text::Fault::Misspelled { 0x0035_39E5 } else { 0x00D0_6000 };
			let pen = CreatePen(PS_SOLID, 1, COLORREF(color));
			let old = SelectObject(dc, HGDIOBJ(pen.0));
			let wave: Vec<POINT> = (area.left..=area.right)
				.step_by(2)
				.enumerate()
				.map(|(i, x)| POINT { x, y: area.bottom - 1 - 2 * (i as i32 % 2) })
				.collect();
			let _ = Polyline(dc, &wave);
			SelectObject(dc, old);
			let _ = DeleteObject(HGDIOBJ(pen.0));
		}
		ReleaseDC(Some(hwnd), dc);
	}
}

/// The mistake at an offset into the text, or that ends there, and the word it's about.
pub fn mistake_at(hwnd: HWND, at: usize) -> Option<(Mistake, String)> {
	with_state(hwnd, |s| {
		let find = |inclusive: bool| {
			s.mistakes.iter().find(|m| m.range.contains(&at) || (inclusive && m.range.end == at)).cloned()
		};
		let mistake = find(false).or_else(|| find(true))?;
		let word = String::from_utf16_lossy(s.seen.text.get(mistake.range.clone())?);
		Some((mistake, word))
	})
	.flatten()
}

/// Replaces part of the text, as if typed, so it can be undone.
pub fn replace(hwnd: HWND, start: usize, end: usize, with: &str) {
	send(hwnd, EM_SETSEL, start, end as isize);
	let with = HSTRING::from(with);
	send(hwnd, EM_REPLACESEL, 1, with.as_ptr() as isize);
}

/// Does what a screen reader asked for.
fn perform(hwnd: HWND, request: ActionRequest) {
	match (request.action, request.data) {
		(Action::Focus, _) => {
			let _ = unsafe { SetFocus(Some(hwnd)) };
		}
		(Action::SetTextSelection, Some(ActionData::SetTextSelection(selection))) => {
			let ends = with_state(hwnd, |s| {
				Some((text::offset_of(&s.runs, &selection.anchor)?, text::offset_of(&s.runs, &selection.focus)?))
			});
			if let Some((anchor, focus)) = ends.flatten() {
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
