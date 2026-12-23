//! Finds mistakes with the spell checker built into Windows.

use std::{cell::RefCell, mem::ManuallyDrop, ops::Range};

use windows::{
	Win32::{
		Globalization::{
			CORRECTIVE_ACTION_DELETE, CORRECTIVE_ACTION_REPLACE, GetLocaleInfoEx, GetUserDefaultLocaleName,
			ISpellChecker, ISpellCheckerFactory, LOCALE_SLOCALIZEDDISPLAYNAME, SpellCheckerFactory,
		},
		System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IEnumString},
	},
	core::{HSTRING, PWSTR},
};

use super::Settings;

/// Longer texts aren't checked, since that happens on every change.
const MAX_CHECKED: usize = 20_000;
const MAX_SUGGESTIONS: usize = 7;

/// Something wrong with a stretch of text, in UTF-16 units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mistake {
	pub range: Range<usize>,
	/// The word is right, but is there twice in a row.
	pub repeated: bool,
	/// What the checker would put there without asking.
	pub replacement: Option<String>,
}

thread_local! {
	static SETTINGS: RefCell<Settings> = RefCell::new(Settings::default());
	/// The checker and the language setting it was made for. Never released: it lives in another
	/// process, and as this one ends, waiting for that one's answer can take forever.
	static CHECKER: RefCell<Option<(String, ManuallyDrop<ISpellChecker>)>> = const { RefCell::new(None) };
}

pub fn configure(settings: Settings) {
	SETTINGS.with(|s| *s.borrow_mut() = settings);
}

unsafe fn take_string(from: PWSTR) -> Option<String> {
	if from.is_null() {
		return None;
	}
	let string = unsafe { from.to_string() }.ok();
	unsafe { CoTaskMemFree(Some(from.0.cast_const().cast())) };
	string
}

fn strings(list: &IEnumString) -> Vec<String> {
	let mut out = Vec::new();
	loop {
		let mut item = [PWSTR::null()];
		let mut got = 0;
		if unsafe { list.Next(&mut item, Some(&raw mut got)) }.is_err() || got == 0 {
			return out;
		}
		out.extend(unsafe { take_string(item[0]) });
	}
}

fn factory() -> Option<ISpellCheckerFactory> {
	unsafe { CoCreateInstance(&SpellCheckerFactory, None, CLSCTX_INPROC_SERVER) }.ok()
}

fn supported(factory: &ISpellCheckerFactory) -> Vec<String> {
	unsafe { factory.SupportedLanguages() }.map_or_else(|_| Vec::new(), |list| strings(&list))
}

/// Every language Windows can check, as its tag and its name, sorted by name.
pub fn languages() -> Vec<(String, String)> {
	let Some(factory) = factory() else { return Vec::new() };
	let mut languages: Vec<_> = supported(&factory)
		.into_iter()
		.map(|tag| {
			let mut name = [0; 128];
			let len = unsafe { GetLocaleInfoEx(&HSTRING::from(&tag), LOCALE_SLOCALIZEDDISPLAYNAME, Some(&mut name)) };
			let len = usize::try_from(len).unwrap_or(0).saturating_sub(1);
			let name = if len == 0 { tag.clone() } else { String::from_utf16_lossy(&name[..len]) };
			(tag, name)
		})
		.collect();
	languages.sort_by(|a, b| a.1.cmp(&b.1));
	languages
}

/// Picks the supported language closest to `wanted`: itself, one that differs only by region, or
/// American English.
fn best_match<'a>(wanted: &str, supported: &'a [String]) -> Option<&'a String> {
	let family = |tag: &str| tag.split('-').next().unwrap_or_default().to_ascii_lowercase();
	let find = |matches: &dyn Fn(&str) -> bool| supported.iter().find(|tag| matches(tag));
	find(&|tag| tag.eq_ignore_ascii_case(wanted))
		.or_else(|| find(&|tag| !wanted.is_empty() && family(tag) == family(wanted)))
		.or_else(|| find(&|tag| tag.eq_ignore_ascii_case("en-US")))
		.or_else(|| supported.first())
}

fn create(language: &str) -> Option<ISpellChecker> {
	let factory = factory()?;
	let supported = supported(&factory);
	let mut wanted = language.to_string();
	if wanted.is_empty() {
		let mut locale = [0; 85];
		let len = unsafe { GetUserDefaultLocaleName(&mut locale) };
		wanted = String::from_utf16_lossy(&locale[..usize::try_from(len).unwrap_or(0).saturating_sub(1)]);
	}
	unsafe { factory.CreateSpellChecker(&HSTRING::from(best_match(&wanted, &supported)?)) }.ok()
}

/// The checker for the chosen language. It's handed out rather than borrowed, since calling it can
/// pump messages, which can lead back here.
fn checker() -> Option<ISpellChecker> {
	let language = SETTINGS.with(|s| s.borrow().language.clone());
	let made = CHECKER.with(|c| c.borrow().clone());
	if let Some((made_for, checker)) = made
		&& made_for == language
	{
		return Some(ManuallyDrop::into_inner(checker));
	}
	let checker = create(&language)?;
	CHECKER.with(|c| *c.borrow_mut() = Some((language, ManuallyDrop::new(checker.clone()))));
	Some(checker)
}

/// The text between spaces that `range` is in.
fn token_around(text: &[u16], range: &Range<usize>) -> String {
	let is_space = |unit: &u16| char::from_u32((*unit).into()).is_some_and(char::is_whitespace);
	let start = text[..range.start].iter().rposition(is_space).map_or(0, |at| at + 1);
	let end = text[range.end..].iter().position(is_space).map_or(text.len(), |at| range.end + at);
	String::from_utf16_lossy(&text[start..end])
}

/// Finds the mistakes in `text`, or gives `None` if the checker can't be asked right now. Windows
/// refuses that while a message sent by another program is being handled.
pub fn check(text: &[u16]) -> Option<Vec<Mistake>> {
	let (enabled, skip) = SETTINGS.with(|s| (s.borrow().enabled, s.borrow().skip));
	if !enabled || text.is_empty() || text.len() > MAX_CHECKED {
		return Some(Vec::new());
	}
	let errors = unsafe { checker()?.Check(&HSTRING::from_wide(text)) }.ok()?;
	let mut mistakes = Vec::new();
	loop {
		let mut error = None;
		if unsafe { errors.Next(&raw mut error) }.0 != 0 {
			return Some(mistakes);
		}
		let Some(error) = error else { return Some(mistakes) };
		let (Ok(start), Ok(len)) = (unsafe { error.StartIndex() }, unsafe { error.Length() }) else { continue };
		let range = start as usize..start as usize + len as usize;
		if range.is_empty() || range.end > text.len() || skip(&token_around(text, &range)) {
			continue;
		}
		let action = unsafe { error.CorrectiveAction() }.unwrap_or_default();
		let replacement = (action == CORRECTIVE_ACTION_REPLACE)
			.then(|| unsafe { error.Replacement() }.ok().and_then(|r| unsafe { take_string(r) }))
			.flatten();
		mistakes.push(Mistake { range, repeated: action == CORRECTIVE_ACTION_DELETE, replacement });
	}
}

/// What `word` may have been meant to be, likeliest first.
pub fn suggestions(word: &str, mistake: &Mistake) -> Vec<String> {
	let mut out: Vec<String> = mistake.replacement.iter().cloned().collect();
	if let Some(list) = checker().and_then(|c| unsafe { c.Suggest(&HSTRING::from(word)) }.ok()) {
		for suggestion in strings(&list) {
			// A word the checker knows is suggested as itself.
			if suggestion != word && !out.contains(&suggestion) {
				out.push(suggestion);
			}
		}
	}
	out.truncate(MAX_SUGGESTIONS);
	out
}

/// Adds `word` to the user's Windows dictionary.
pub fn add(word: &str) {
	if let Some(checker) = checker() {
		let _ = unsafe { checker.Add(&HSTRING::from(word)) };
	}
}

/// Accepts `word` until the program ends.
pub fn ignore(word: &str) {
	if let Some(checker) = checker() {
		let _ = unsafe { checker.Ignore(&HSTRING::from(word)) };
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn picks_the_closest_language() {
		let supported = ["de-DE", "en-GB", "en-US"].map(String::from);
		let pick = |wanted| best_match(wanted, &supported).map(String::as_str);
		assert_eq!(pick("EN-us"), Some("en-US"));
		assert_eq!(pick("de-AT"), Some("de-DE"));
		assert_eq!(pick("fr-FR"), Some("en-US"));
		assert_eq!(pick(""), Some("en-US"));
	}

	#[test]
	fn finds_the_token_around_a_word() {
		let text: Vec<u16> = "see https://exampel.com now".encode_utf16().collect();
		assert_eq!(token_around(&text, &(12..19)), "https://exampel.com");
		assert_eq!(token_around(&text, &(0..3)), "see");
		assert_eq!(token_around(&text, &(24..27)), "now");
	}
}
