//! Starts the example and checks it from outside, as a screen reader would see it.

use std::{
	cell::RefCell,
	collections::HashMap,
	env,
	process::{Child, Command, ExitCode},
	thread::sleep,
	time::{Duration, Instant},
};

use windows::{
	Win32::{
		Foundation::{CloseHandle, GENERIC_ALL, HWND, LPARAM, RECT, WPARAM},
		Graphics::Gdi::{GetDC, GetPixel, ReleaseDC},
		System::{
			Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
			Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE},
			Ole::{SafeArrayAccessData, SafeArrayGetUBound, SafeArrayUnaccessData},
			StationsAndDesktops::{CloseDesktop, CreateDesktopW},
			Threading::{
				AttachThreadInput, CreateProcessW, GetCurrentThreadId, GetExitCodeProcess, INFINITE,
				PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
			},
			Variant::{VARIANT, VT_ARRAY, VT_I4},
		},
		UI::{
			Accessibility::*,
			Controls::{EM_GETSEL, EM_POSFROMCHAR, EM_SETSEL},
			Input::KeyboardAndMouse::{
				SetKeyboardState, VK_BACK, VK_DOWN, VK_END, VK_ESCAPE, VK_F10, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT,
				VK_SHIFT, VK_TAB, VK_UP,
			},
			WindowsAndMessaging::*,
		},
	},
	core::{HSTRING, IUnknown, PWSTR, Result, w},
};

struct App(Child);

impl Drop for App {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

fn wait_for<T>(mut get: impl FnMut() -> Option<T>) -> Option<T> {
	let start = Instant::now();
	while start.elapsed() < Duration::from_secs(10) {
		if let Some(found) = get() {
			return Some(found);
		}
		sleep(Duration::from_millis(20));
	}
	None
}

fn find_edit(window: HWND) -> Option<HWND> {
	unsafe extern "system" fn visit(hwnd: HWND, out: LPARAM) -> windows::core::BOOL {
		let mut name = [0u16; 64];
		let len = unsafe { GetClassNameW(hwnd, &mut name) } as usize;
		if String::from_utf16_lossy(&name[..len]) == "WordsmithEdit" {
			unsafe { *(out.0 as *mut Option<HWND>) = Some(hwnd) };
			return false.into();
		}
		true.into()
	}
	let mut found: Option<HWND> = None;
	let _ = unsafe { EnumChildWindows(Some(window), Some(visit), LPARAM(&raw mut found as isize)) };
	found
}

/// "none", "mixed", "unsupported", or the annotation numbers.
fn annotations(uia: &IUIAutomation, range: &IUIAutomationTextRange) -> Result<String> {
	unsafe {
		let value: VARIANT = range.GetAttributeValue(UIA_AnnotationTypesAttributeId)?;
		let inner = &value.Anonymous.Anonymous;
		if inner.vt.0 != VT_ARRAY.0 | VT_I4.0 {
			let Ok(object) = IUnknown::try_from(&value) else { return Ok(format!("vt {}", inner.vt.0)) };
			return Ok(if object == uia.ReservedMixedAttributeValue()? {
				"mixed".into()
			} else if object == uia.ReservedNotSupportedValue()? {
				"unsupported".into()
			} else {
				"unknown object".into()
			});
		}
		let array = inner.Anonymous.parray;
		let count = SafeArrayGetUBound(array, 1)? + 1;
		let mut data = std::ptr::null_mut();
		SafeArrayAccessData(array, &mut data)?;
		let items = (0..count as usize).map(|i| (*data.cast::<i32>().add(i)).to_string()).collect::<Vec<_>>();
		SafeArrayUnaccessData(array)?;
		Ok(if items.is_empty() { "none".into() } else { items.join(",") })
	}
}

fn units(uia: &IUIAutomation, pattern: &IUIAutomationTextPattern, unit: TextUnit) -> Result<Vec<(String, String)>> {
	unsafe {
		let range = pattern.DocumentRange()?;
		range.MoveEndpointByRange(TextPatternRangeEndpoint_End, &range.Clone()?, TextPatternRangeEndpoint_Start)?;
		let mut out = Vec::new();
		loop {
			range.ExpandToEnclosingUnit(unit)?;
			out.push((range.GetText(-1)?.to_string(), annotations(uia, &range)?));
			let at_end = range.CompareEndpoints(
				TextPatternRangeEndpoint_End,
				&pattern.DocumentRange()?,
				TextPatternRangeEndpoint_End,
			)? >= 0;
			if at_end || range.Move(unit, 1)? == 0 {
				return Ok(out);
			}
		}
	}
}

fn misspelled(uia: &IUIAutomation, pattern: &IUIAutomationTextPattern) -> Result<Vec<String>> {
	let error = AnnotationType_SpellingError.0.to_string();
	Ok(units(uia, pattern, TextUnit_Format)?.into_iter().filter(|(_, a)| *a == error).map(|(t, _)| t).collect())
}

fn native_caret(edit: HWND) -> usize {
	(unsafe { SendMessageW(edit, EM_GETSEL, None, None) }.0 & 0xFFFF) as usize
}

fn caret_unit(pattern: &IUIAutomationTextPattern, unit: TextUnit) -> Result<String> {
	unsafe {
		let range = pattern.GetSelection()?.GetElement(0)?;
		range.ExpandToEnclosingUnit(unit)?;
		Ok(range.GetText(-1)?.to_string())
	}
}

thread_local!(static CARET_EVENTS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) });

unsafe extern "system" fn on_win_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, object: i32, _: i32, _: u32, _: u32) {
	// The two that NVDA takes to mean that the caret has moved. It drops the first for windows that
	// have nothing to do with the foreground one, which here means the example's.
	let in_app = || {
		let mut title = [0u16; 64];
		let n = unsafe { GetWindowTextW(GetAncestor(hwnd, GA_ROOTOWNER), &mut title) } as usize;
		String::from_utf16_lossy(&title[..n]) == "Spelling example"
	};
	if object == OBJID_CARET.0 && (event == EVENT_OBJECT_SHOW || (event == EVENT_OBJECT_LOCATIONCHANGE && in_app())) {
		CARET_EVENTS.with(|e| e.borrow_mut().push(event));
	}
}

/// Presses `vk` `times` times and reads the character at the caret as soon as the system says the
/// caret moved, as NVDA does. Returns how many reads were out of date and how many had no event.
fn stale_reads(
	pattern: &IUIAutomationTextPattern,
	edit: HWND,
	vk: u16,
	times: usize,
) -> Result<(usize, usize, Vec<u32>)> {
	let position = || unsafe {
		let range = pattern.DocumentRange()?;
		let caret = pattern.GetSelection()?.GetElement(0)?;
		range.MoveEndpointByRange(TextPatternRangeEndpoint_End, &caret, TextPatternRangeEndpoint_End)?;
		Ok::<_, windows::core::Error>(range.GetText(-1)?.len())
	};
	let pump = || unsafe {
		let mut msg = MSG::default();
		while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
			DispatchMessageW(&msg);
		}
	};
	let (mut stale, mut silent, mut seen) = (0, 0, Vec::new());
	for _ in 0..times {
		pump();
		CARET_EVENTS.with(|e| e.borrow_mut().clear());
		unsafe { PostMessageW(Some(edit), WM_KEYDOWN, WPARAM(vk.into()), LPARAM(1))? };
		let start = Instant::now();
		while CARET_EVENTS.with(|e| e.borrow().is_empty()) && start.elapsed() < Duration::from_millis(200) {
			pump();
		}
		silent += usize::from(CARET_EVENTS.with(|e| e.borrow().is_empty()));
		let read = position()?;
		sleep(Duration::from_millis(25));
		stale += usize::from(read != position()?);
		pump();
		seen = CARET_EVENTS.with(|e| e.borrow().clone());
	}
	Ok((stale, silent, seen))
}

fn focused(thread: u32) -> HWND {
	let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
	let _ = unsafe { GetGUIThreadInfo(thread, &mut info) };
	info.hwndFocus
}

fn run() -> Result<bool> {
	let mut ok = true;
	let mut check = |what: &str, pass: bool, detail: String| {
		println!("{} {what}: {detail}", if pass { "PASS" } else { "FAIL" });
		ok &= pass;
	};
	unsafe {
		CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
		let exe = env::current_exe().unwrap().with_file_name("spelling-example.exe");
		let app = App(Command::new(exe).arg("--probe").spawn().expect("build the example first"));
		let edit = wait_for(|| {
			let window = FindWindowW(None, w!("Spelling example")).ok()?;
			let mut process = 0;
			GetWindowThreadProcessId(window, Some(&mut process));
			(process == app.0.id() && IsWindowVisible(window).as_bool()).then(|| find_edit(window)).flatten()
		})
		.expect("the example window never appeared");
		let thread = GetWindowThreadProcessId(edit, None);
		// Posted, so they go through wxWidgets' message loop like real keys.
		let key = |vk: u16| {
			PostMessageW(Some(edit), WM_KEYDOWN, WPARAM(vk.into()), LPARAM(1)).unwrap();
			PostMessageW(Some(edit), WM_KEYUP, WPARAM(vk.into()), LPARAM(0xC000_0001)).unwrap();
			sleep(Duration::from_millis(60));
		};
		let type_text = |text: &str| {
			for unit in text.encode_utf16() {
				PostMessageW(Some(edit), WM_CHAR, WPARAM(unit.into()), LPARAM(1)).unwrap();
			}
			sleep(Duration::from_millis(400));
		};

		let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
		check("native provider", UiaHasServerSideProvider(edit).as_bool(), String::new());
		let element = uia.ElementFromHandle(edit)?;
		let (name, class, kind) = (element.CurrentName()?, element.CurrentClassName()?, element.CurrentControlType()?);
		check(
			"element",
			kind == UIA_EditControlTypeId || kind == UIA_DocumentControlTypeId,
			format!("{name:?}, class {class:?}, type {}", kind.0),
		);
		let pattern: IUIAutomationTextPattern = element.GetCurrentPatternAs(UIA_TextPatternId)?;

		let found = misspelled(&uia, &pattern)?;
		check("mistakes", found == ["sentense", "mistaks", "wrogn"], format!("{found:?}"));
		let formats = units(&uia, &pattern, TextUnit_Format)?;
		println!("     format units: {formats:?}");
		let lines: Vec<_> = units(&uia, &pattern, TextUnit_Line)?.into_iter().map(|(t, _)| t).collect();
		check("lines", lines.len() == 3, format!("{lines:?}"));
		let words: Vec<_> = units(&uia, &pattern, TextUnit_Word)?.into_iter().map(|(t, _)| t).collect();
		check("words", words.first().is_some_and(|w| w == "This "), format!("{words:?}"));

		key(VK_RIGHT.0);
		key(VK_RIGHT.0);
		let (caret, character) = (native_caret(edit), caret_unit(&pattern, TextUnit_Character)?);
		check("Right twice", caret == 2 && character == "i", format!("caret {caret}, character {character:?}"));
		key(VK_LEFT.0);
		let character = caret_unit(&pattern, TextUnit_Character)?;
		check("Left", character == "h", format!("character {character:?}"));

		let hook = SetWinEventHook(
			EVENT_OBJECT_SHOW,
			EVENT_OBJECT_LOCATIONCHANGE,
			None,
			Some(on_win_event),
			app.0.id(),
			0,
			WINEVENT_OUTOFCONTEXT,
		);
		for (what, vk) in [("Right", VK_RIGHT.0), ("Left", VK_LEFT.0)] {
			let (stale, silent, events) = stale_reads(&pattern, edit, vk, 60)?;
			let detail = format!("{stale} of 60 out of date, {silent} without an event, last events {events:x?}");
			check(&format!("reads on caret events, {what}"), stale == 0 && silent == 0, detail);
		}
		// Changes the text, so it's put back after.
		SendMessageW(edit, EM_SETSEL, Some(WPARAM(20)), Some(LPARAM(20)));
		let mut original = [0u16; 128];
		SendMessageW(edit, WM_GETTEXT, Some(WPARAM(128)), Some(LPARAM(original.as_mut_ptr() as isize)));
		let (stale, silent, events) = stale_reads(&pattern, edit, VK_BACK.0, 15)?;
		let detail = format!("{stale} of 15 out of date, {silent} without an event, last events {events:x?}");
		check("reads on caret events, Backspace", stale == 0 && silent == 0, detail);
		SendMessageW(edit, WM_SETTEXT, None, Some(LPARAM(original.as_ptr() as isize)));
		let _ = UnhookWinEvent(hook);

		let mut wrong = Vec::new();
		for vk in [VK_DOWN.0, VK_RIGHT.0, VK_RIGHT.0, VK_END.0, VK_HOME.0, VK_UP.0] {
			key(vk);
			let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
			GetGUIThreadInfo(thread, &mut info)?;
			let at = SendMessageW(edit, EM_POSFROMCHAR, Some(WPARAM(native_caret(edit))), None).0;
			let (x, y) = (i32::from(at as i16), i32::from((at >> 16) as i16));
			let caret = info.rcCaret;
			let shown = info.flags.0 & GUI_CARETBLINKING.0 != 0;
			if info.hwndCaret != edit || !shown || (caret.left - x).abs() > 1 || (caret.top - y).abs() > 1 {
				wrong.push((vk, shown, (caret.left, caret.top), (x, y)));
			}
		}
		check("caret drawn in the right place", wrong.is_empty(), format!("{wrong:?}"));

		let end = pattern.DocumentRange()?;
		end.MoveEndpointByRange(TextPatternRangeEndpoint_Start, &end.Clone()?, TextPatternRangeEndpoint_End)?;
		end.Select()?;
		sleep(Duration::from_millis(200));
		let (caret, len) = (native_caret(edit), SendMessageW(edit, WM_GETTEXTLENGTH, None, None).0 as usize);
		check("caret set through UIA", caret == len, format!("{caret} of {len}"));

		key(VK_END.0);
		type_text(" tpying");
		let found = misspelled(&uia, &pattern)?;
		check("unfinished word not marked", !found.iter().any(|f| f == "tpying"), format!("{found:?}"));
		type_text(" ");
		let found = misspelled(&uia, &pattern)?;
		check("finished word marked", found.iter().any(|f| f == "tpying"), format!("{found:?}"));

		type_text("the the @jsmiht www.exampel.com ");
		let marked: Vec<_> =
			units(&uia, &pattern, TextUnit_Format)?.into_iter().filter(|(_, a)| a != "unsupported").collect();
		let repeated = marked.contains(&("the".into(), AnnotationType_GrammarError.0.to_string()));
		let skipped = !marked.iter().any(|(t, _)| t.contains("smiht") || t.contains("exampel"));
		check("repeated words, links and mentions", repeated && skipped, format!("{marked:?}"));

		// Shift+F10 on the first mistake. The key state stays shared from here on.
		SendMessageW(edit, EM_SETSEL, Some(WPARAM(7)), Some(LPARAM(7)));
		AttachThreadInput(GetCurrentThreadId(), thread, true).ok()?;
		let mut keys = [0u8; 256];
		keys[usize::from(VK_SHIFT.0)] = 0x80;
		SetKeyboardState(&keys)?;
		PostMessageW(Some(edit), WM_SYSKEYDOWN, WPARAM(VK_F10.0.into()), LPARAM(1))?;
		let menu = wait_for(|| FindWindowW(w!("#32768"), None).ok().filter(|m| IsWindowVisible(*m).as_bool()));
		SetKeyboardState(&[0; 256])?;
		let mut items = Vec::new();
		if let Some(menu) = menu {
			let menu = HMENU(SendMessageW(menu, MN_GETHMENU, None, None).0 as *mut _);
			for i in 0..GetMenuItemCount(Some(menu)) {
				let mut label = [0u16; 128];
				let n = GetMenuStringW(menu, i as u32, Some(&mut label), MF_BYPOSITION) as usize;
				items.push(String::from_utf16_lossy(&label[..n]));
			}
		}
		let expected = ["sentence", "Add \"sentense\" to dict&ionary", "&Undo", "Cu&t", "&Copy", "&Paste"];
		let complete = expected.iter().all(|e| items.iter().any(|i| i == e));
		check("Shift+F10 menu", complete && items[0] == "sentence", format!("{items:?}"));
		if menu.is_some() {
			key(VK_DOWN.0);
			key(VK_RETURN.0);
			sleep(Duration::from_millis(200));
		}
		let line = units(&uia, &pattern, TextUnit_Line)?.remove(0).0;
		check("suggestion used", line == "This sentence has two mistaks.\r\n", format!("{line:?}"));
		SendMessageW(edit, WM_UNDO, None, None);
		let line = units(&uia, &pattern, TextUnit_Line)?.remove(0).0;
		check("suggestion undone", line == "This sentense has two mistaks.\r\n", format!("{line:?}"));

		// The undo was sent from here, when Windows won't let the box ask the spell checker.
		sleep(Duration::from_millis(300));
		let found = misspelled(&uia, &pattern)?;
		let marked = found.iter().any(|f| f == "sentense");
		check("checked after a change by another program", marked, format!("{found:?}"));

		let mut area = RECT::default();
		GetClientRect(edit, &mut area)?;
		let dc = GetDC(Some(edit));
		let mut colors = HashMap::<u32, usize>::new();
		for y in 0..area.bottom {
			for x in 0..area.right {
				*colors.entry(GetPixel(dc, x, y).0).or_default() += 1;
			}
		}
		ReleaseDC(Some(edit), dc);
		let red = colors.get(&0x0035_39E5).copied().unwrap_or_default();
		let mut colors: Vec<_> = colors.into_iter().map(|(color, count)| (count, format!("{color:06x}"))).collect();
		colors.sort_by(|a, b| b.cmp(a));
		colors.truncate(6);
		check("underlines drawn", red > 20, format!("{red} red pixels, commonest {colors:?}"));

		let whole = pattern.DocumentRange()?.GetText(-1)?.to_string();
		let mut native = vec![0u16; whole.len() * 2 + 16];
		let got =
			SendMessageW(edit, WM_GETTEXT, Some(WPARAM(native.len())), Some(LPARAM(native.as_mut_ptr() as isize)));
		let native = String::from_utf16_lossy(&native[..got.0 as usize]);
		check("text matches the control", whole == native, format!("{} units", native.encode_utf16().count()));

		// Completion: a click on the second suggestion, then Escape on another list. Down and Enter
		// can't be tried here: wxWidgets only sees those as real keys, which other desktops don't get.
		let list = FindWindowExW(Some(GetParent(GetParent(edit)?)?), None, w!("ListBox"), None)?;
		let shown = || IsWindowVisible(list).as_bool();
		SetKeyboardState(&[0; 256])?;
		SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
		type_text("a\rhi 😀 @ja");
		let opened = shown();
		let height = SendMessageW(list, LB_GETITEMHEIGHT, None, None).0;
		let second = LPARAM(((height * 3 / 2) << 16) | 5);
		PostMessageW(Some(list), WM_LBUTTONDOWN, WPARAM(1), second)?;
		PostMessageW(Some(list), WM_LBUTTONUP, WPARAM(0), second)?;
		sleep(Duration::from_millis(200));
		let text = || Ok::<_, windows::core::Error>(pattern.DocumentRange()?.GetText(-1)?.to_string());
		let (now, closed) = (text()?, !shown());
		let right = now == "a\r\nhi 😀 @jamal@example.social ";
		check("mention completed", opened && closed && right, format!("opened {opened}, closed {closed}, {now:?}"));
		type_text("#ru");
		let opened = shown();
		key(VK_ESCAPE.0);
		let (now, closed) = (text()?, !shown());
		let kept = now.ends_with(" #ru") && IsWindow(Some(edit)).as_bool();
		check(
			"Escape closes the list only",
			opened && closed && kept,
			format!("opened {opened}, closed {closed}, {now:?}"),
		);

		// The box for one line, by way of its label's Alt+O.
		SetKeyboardState(&[0; 256])?;
		PostMessageW(Some(edit), WM_SYSCHAR, WPARAM(usize::from(b'o')), LPARAM(1 << 29))?;
		sleep(Duration::from_millis(200));
		let line = focused(thread);
		check("a label's key", line != edit, String::new());
		if line != edit {
			let line_pattern: IUIAutomationTextPattern =
				uia.ElementFromHandle(line)?.GetCurrentPatternAs(UIA_TextPatternId)?;
			let found = misspelled(&uia, &line_pattern)?;
			let mut area = RECT::default();
			GetWindowRect(line, &mut area)?;
			let height = area.bottom - area.top;
			let good = found == ["Anohter"] && (15..60).contains(&height);
			check("box for one line", good, format!("{found:?}, {height} pixels high"));
			PostMessageW(Some(line), WM_KEYDOWN, WPARAM(VK_RETURN.0.into()), LPARAM(1))?;
			sleep(Duration::from_millis(200));
			let now = line_pattern.DocumentRange()?.GetText(-1)?.to_string();
			check("Enter given to the app", now == "Enter used", format!("{now:?}"));
			let host = GetParent(line)?;
			let mut enabled = Vec::new();
			for yes in [false, true] {
				SendMessageW(host, WM_ENABLE, Some(WPARAM(yes.into())), None);
				enabled.push(uia.ElementFromHandle(line)?.CurrentIsEnabled()?.as_bool());
			}
			// Disabling took the focus away.
			SendMessageW(host, WM_SETFOCUS, None, None);
			check("disabled and enabled", enabled == [false, true], format!("{enabled:?}"));
			PostMessageW(Some(line), WM_SYSCHAR, WPARAM(usize::from(b'c')), LPARAM(1 << 29))?;
			sleep(Duration::from_millis(200));
			check("a label's key into the box", focused(thread) == edit, String::new());
			// One that nothing has must leave everything as it was.
			PostMessageW(Some(edit), WM_SYSCHAR, WPARAM(usize::from(b'q')), LPARAM(1 << 29))?;
			sleep(Duration::from_millis(200));
			check("a key nothing has", focused(thread) == edit, String::new());
		}

		let mut visited = Vec::new();
		for _ in 0..4 {
			let from = focused(thread);
			SetKeyboardState(&[0; 256])?;
			PostMessageW(Some(from), WM_KEYDOWN, WPARAM(VK_TAB.0.into()), LPARAM(1)).unwrap();
			sleep(Duration::from_millis(150));
			let mut class = [0u16; 64];
			let n = GetClassNameW(focused(thread), &mut class) as usize;
			visited.push(String::from_utf16_lossy(&class[..n]));
		}
		check("Tab cycle", visited == ["WordsmithEdit", "Button", "Edit", "WordsmithEdit"], format!("{visited:?}"));
		let now = SendMessageW(edit, WM_GETTEXTLENGTH, None, None).0 as usize;
		check("Tab typed nothing", now == text()?.encode_utf16().count(), format!("{now}"));
	}
	Ok(ok)
}

/// Runs this program again on a desktop of its own, so that the user's keys and focus can't get
/// into the test, nor the test into their work.
fn run_isolated() -> Result<u32> {
	unsafe {
		let desktop = CreateDesktopW(w!("spelling-probe"), None, None, Default::default(), GENERIC_ALL.0, None)?;
		let exe = HSTRING::from(env::current_exe().unwrap().as_path());
		let mut command: Vec<u16> = "probe --inner\0".encode_utf16().collect();
		let mut name: Vec<u16> = "spelling-probe\0".encode_utf16().collect();
		let startup = STARTUPINFOW {
			cb: size_of::<STARTUPINFOW>() as u32,
			lpDesktop: PWSTR(name.as_mut_ptr()),
			dwFlags: STARTF_USESTDHANDLES,
			hStdOutput: GetStdHandle(STD_OUTPUT_HANDLE)?,
			hStdError: GetStdHandle(STD_ERROR_HANDLE)?,
			..Default::default()
		};
		let mut process = PROCESS_INFORMATION::default();
		let flags = PROCESS_CREATION_FLAGS::default();
		CreateProcessW(
			&exe,
			Some(PWSTR(command.as_mut_ptr())),
			None,
			None,
			true,
			flags,
			None,
			None,
			&startup,
			&mut process,
		)?;
		WaitForSingleObject(process.hProcess, INFINITE);
		let mut code = 1;
		GetExitCodeProcess(process.hProcess, &mut code)?;
		CloseHandle(process.hThread)?;
		CloseHandle(process.hProcess)?;
		CloseDesktop(desktop)?;
		Ok(code)
	}
}

fn main() -> ExitCode {
	let inner = env::args().any(|a| a == "--inner");
	let passed = if inner { run() } else { run_isolated().map(|code| code == 0) };
	match passed {
		Ok(true) => ExitCode::SUCCESS,
		Ok(false) => ExitCode::FAILURE,
		Err(error) => {
			println!("FAIL {error}");
			ExitCode::FAILURE
		}
	}
}
