//! Finds misspelled words with the spell checker built into Windows.

use std::{cell::OnceCell, ops::Range};

use windows::{
	Win32::{
		Globalization::{GetUserDefaultLocaleName, ISpellChecker, ISpellCheckerFactory, SpellCheckerFactory},
		System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
	},
	core::{PCWSTR, w},
};

fn create() -> Option<ISpellChecker> {
	unsafe {
		let factory: ISpellCheckerFactory = CoCreateInstance(&SpellCheckerFactory, None, CLSCTX_INPROC_SERVER).ok()?;
		let mut locale = [0u16; 85];
		GetUserDefaultLocaleName(&mut locale);
		let user = PCWSTR(locale.as_ptr());
		let supported = factory.IsSupported(user).is_ok_and(|yes| yes.as_bool());
		factory.CreateSpellChecker(if supported { user } else { w!("en-US") }).ok()
	}
}

/// The misspelled ranges of `text`, in UTF-16 units.
pub fn check(text: &[u16]) -> Vec<Range<usize>> {
	thread_local!(static CHECKER: OnceCell<Option<ISpellChecker>> = const { OnceCell::new() });
	// Cloned out, since the checker can pump messages, which can lead back here.
	let Some(checker) = CHECKER.with(|c| c.get_or_init(create).clone()) else { return Vec::new() };
	let text_z: Vec<u16> = text.iter().copied().chain([0]).collect();
	let mut found = Vec::new();
	unsafe {
		let Ok(errors) = checker.Check(PCWSTR(text_z.as_ptr())) else { return found };
		loop {
			let mut error = None;
			if errors.Next(&mut error).0 != 0 {
				break;
			}
			let Some(error) = error else { break };
			if let (Ok(start), Ok(len)) = (error.StartIndex(), error.Length()) {
				let range = start as usize..(start + len) as usize;
				if !range.is_empty() && range.end <= text.len() {
					found.push(range);
				}
			}
		}
	}
	found
}
