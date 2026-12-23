//! An editor-style completion list for what follows a trigger character in a text box.
//!
//! Typing "@" offers people, say, and typing on narrows the list and asks a [`Search`] for more. Up and Down pick, Enter or Tab insert the suggestion and a space, Escape
//! dismisses, and Ctrl+Space brings the list back.
//!
//! Focus never leaves the text box, since a list that took focus would break typing, so the
//! highlighted suggestion is spoken through the app's own speech. The list under the text box is
//! only there for sighted users, who can also click a suggestion.
//!
//! ```no_run
//! # use std::{rc::Rc, sync::Arc};
//! # use wxdragon::{event::KeyboardEvent, prelude::*};
//! # use wordsmith::completion::{Completer, Detail, Speech, Suggestion, Trigger};
//! # fn build(dialog: Dialog, panel: Panel, text: TextCtrl, list: ListBox) {
//! let mention = Trigger {
//!     sigil: '@',
//!     name: "Mention",
//!     verb: "mentioned",
//!     is_query_char: |c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'),
//!     repeats: true,
//!     detail: Detail::Name,
//! };
//! let people = vec![Suggestion::new("jane@example.social", "Jane Doe")];
//! let search: Arc<dyn Fn(usize, &str) -> Vec<Suggestion> + Send + Sync> = Arc::new(|_, _| Vec::new());
//! let speak = Rc::new(|text: &str, _: Speech| println!("{text}"));
//! let (completer, timer) =
//!     Completer::new(&dialog, panel, text, list, vec![(mention, people)], Some(search), speak);
//! let changed = completer.clone();
//! text.on_text_changed(move |_| changed.refresh());
//! dialog.bind_internal(EventType::CHAR_HOOK, move |event| {
//!     let key = KeyboardEvent::new(event);
//!     key.event.skip(!completer.handle_key(&key));
//! });
//! # drop(timer);
//! # }
//! ```

use std::{
	cell::{RefCell, RefMut},
	collections::{HashMap, HashSet},
	ops::Range,
	rc::Rc,
	sync::{
		Arc,
		mpsc::{self, Receiver, Sender},
	},
	thread,
	time::{Duration, Instant},
};

use wxdragon::{event::KeyboardEvent, prelude::*};

use crate::text_pos;

/// A run of query characters longer than this after a trigger isn't a query.
const MAX_QUERY_CHARS: usize = 80;
/// How many suggestions the list holds at most.
const MAX_SUGGESTIONS: usize = 50;
/// How long typing has to pause before a search starts.
const SEARCH_DELAY: Duration = Duration::from_millis(300);
/// How often search results are collected and a due search is started.
const POLL_INTERVAL_MS: i32 = 100;

/// A character that starts a query, and how its suggestions read.
#[derive(Clone, Copy, Debug)]
pub struct Trigger {
	/// The character that starts a query, such as '@'. It has to start a word, so the "@" in an
	/// email address or the "#" in "C#" doesn't count.
	pub sigil: char,
	/// What's being suggested, as in "Mention suggestions" when the list opens.
	pub name: &'static str,
	/// What inserting one did, as in "Jane Doe mentioned".
	pub verb: &'static str,
	/// The characters a query can hold, besides the sigil when [`Self::repeats`] is set.
	pub is_query_char: fn(char) -> bool,
	/// Whether the sigil can come up again inside a query, as in "@user@domain".
	pub repeats: bool,
	/// What a suggestion's [`Suggestion::detail`] is.
	pub detail: Detail,
}

/// What a suggestion's [`Suggestion::detail`] says about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
	/// The detail names it, like a person's display name: it's shown and said first, typing any
	/// of its words finds it, and it's what's said once the suggestion is inserted.
	Name,
	/// The detail describes it, like how many people use a hashtag: it's shown and said after.
	Note,
}

impl Trigger {
	fn insert(&self, suggestion: &Suggestion) -> String {
		format!("{}{}", self.sigil, suggestion.text)
	}

	fn label(&self, suggestion: &Suggestion) -> String {
		self.pair(suggestion, " (", ")")
	}

	fn spoken(&self, suggestion: &Suggestion) -> String {
		self.pair(suggestion, ", ", "")
	}

	fn pair(&self, suggestion: &Suggestion, between: &str, after: &str) -> String {
		let insert = self.insert(suggestion);
		let detail = &suggestion.detail;
		match (self.detail, detail.is_empty()) {
			(_, true) => insert,
			(Detail::Name, false) => format!("{detail}{between}{insert}{after}"),
			(Detail::Note, false) => format!("{insert}{between}{detail}{after}"),
		}
	}

	fn accepted(&self, suggestion: &Suggestion) -> String {
		let what = if self.detail == Detail::Name && !suggestion.detail.is_empty() {
			suggestion.detail.clone()
		} else {
			self.insert(suggestion)
		};
		format!("{what} {}", self.verb)
	}

	fn matches(&self, suggestion: &Suggestion, query: &str) -> bool {
		if query.is_empty() || suggestion.text.to_lowercase().starts_with(query) {
			return true;
		}
		if self.detail == Detail::Note {
			return false;
		}
		let name = suggestion.detail.to_lowercase();
		name.starts_with(query) || name.split_whitespace().any(|word| word.starts_with(query))
	}
}

/// One thing that can be inserted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
	/// What goes after the sigil: a handle, a tag's name, an issue number.
	pub text: String,
	/// A name or note for it, as its trigger's [`Detail`] says. Empty when there's none.
	pub detail: String,
}

impl Suggestion {
	pub fn new(text: impl Into<String>, detail: impl Into<String>) -> Self {
		Self { text: text.into(), detail: detail.into() }
	}
}

/// Suggestions without repeats, compared ignoring case, in the order first seen. A repeat fills in
/// the detail when the first one had none.
#[derive(Clone, Debug, Default)]
pub struct Pool {
	list: Vec<Suggestion>,
	index: HashMap<String, usize>,
}

impl Pool {
	pub fn add(&mut self, suggestion: Suggestion) {
		let key = suggestion.text.to_lowercase();
		if let Some(&i) = self.index.get(&key) {
			if self.list[i].detail.is_empty() {
				self.list[i].detail = suggestion.detail;
			}
			return;
		}
		self.index.insert(key, self.list.len());
		self.list.push(suggestion);
	}

	#[must_use]
	pub fn as_slice(&self) -> &[Suggestion] {
		&self.list
	}

	#[must_use]
	pub fn into_vec(self) -> Vec<Suggestion> {
		self.list
	}
}

impl Extend<Suggestion> for Pool {
	fn extend<I: IntoIterator<Item = Suggestion>>(&mut self, iter: I) {
		for suggestion in iter {
			self.add(suggestion);
		}
	}
}

impl FromIterator<Suggestion> for Pool {
	fn from_iter<I: IntoIterator<Item = Suggestion>>(iter: I) -> Self {
		let mut pool = Self::default();
		pool.extend(iter);
		pool
	}
}

/// Finds more suggestions for a query, given the index of its trigger and the query lowercased.
///
/// Runs on a worker thread once typing pauses, at most once per query. A failed search should
/// return nothing, which leaves the suggestions already at hand.
pub type Search = Arc<dyn Fn(usize, &str) -> Vec<Suggestion> + Send + Sync>;

/// Says something through the app's speech.
pub type Speak = Rc<dyn Fn(&str, Speech)>;

/// How something should be said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speech {
	/// Cut off whatever is being said, for moving through the list.
	Interrupt,
	/// Wait for what's being said, so the echo of the key just typed isn't cut off.
	Queue,
}

struct Popup {
	trigger: usize,
	/// Char index of the sigil being completed.
	at: usize,
	matches: Vec<Suggestion>,
	selected: usize,
}

impl Popup {
	fn describe(&self, trigger: &Trigger) -> String {
		let spoken = trigger.spoken(&self.matches[self.selected]);
		format!("{spoken}, {} of {}", self.selected + 1, self.matches.len())
	}
}

type Answer = (usize, String, Vec<Suggestion>);

struct Inner {
	triggers: Vec<Trigger>,
	/// Each trigger's suggestions, plus everything a search turned up.
	pools: Vec<Pool>,
	search: Option<Search>,
	/// What searches found, by trigger and lowercased query.
	results: HashMap<(usize, String), Vec<Suggestion>>,
	requested: HashSet<(usize, String)>,
	/// A search to start once typing pauses.
	due: Option<(usize, String, Instant)>,
	popup: Option<Popup>,
	/// The sigil whose suggestions were dismissed or just accepted, so they stay closed while the
	/// caret is still on it.
	dismissed_at: Option<usize>,
	results_tx: Sender<Answer>,
	results_rx: Receiver<Answer>,
}

impl Inner {
	/// The pool's matches for `query` first, then whatever a search found for it.
	fn matches(&self, trigger: usize, query: &str) -> Vec<Suggestion> {
		let rules = &self.triggers[trigger];
		let mut seen = HashSet::new();
		let found = self.results.get(&(trigger, query.to_string())).into_iter().flatten();
		self.pools[trigger]
			.list
			.iter()
			.filter(|s| rules.matches(s, query))
			.chain(found)
			.filter(|s| seen.insert(s.text.to_lowercase()))
			.take(MAX_SUGGESTIONS)
			.cloned()
			.collect()
	}
}

/// The query the caret is in, as (its trigger's index, the sigil's char index, the text typed
/// after it).
fn find_query(triggers: &[Trigger], text: &str, caret: usize) -> Option<(usize, usize, String)> {
	let chars: Vec<char> = text.chars().collect();
	let caret = caret.min(chars.len());
	let mut i = caret;
	while i > 0 {
		i -= 1;
		let c = chars[i];
		if let Some(index) = triggers.iter().position(|t| t.sigil == c) {
			let trigger = &triggers[index];
			if i > 0 && (trigger.is_query_char)(chars[i - 1]) {
				if trigger.repeats {
					continue;
				}
				return None;
			}
			let query: String = chars[i + 1..caret].iter().collect();
			let fits = query.chars().all(|c| (trigger.is_query_char)(c) || (trigger.repeats && c == trigger.sigil));
			return fits.then_some((index, i, query));
		}
		if caret - i > MAX_QUERY_CHARS || !triggers.iter().any(|t| (t.is_query_char)(c)) {
			return None;
		}
	}
	None
}

/// A text box that suggestions can be offered in. Positions are char indices into [`Self::text`].
///
/// [`TextCtrl`] is one, and so is `spelling::TextBox` with the `spelling` feature.
pub trait Field {
	/// The whole text, with "\n" between lines.
	fn text(&self) -> String;

	/// Where the caret is.
	fn caret(&self) -> usize;

	/// Replaces `range` with `with`, leaving the caret after it.
	fn replace(&self, range: Range<usize>, with: &str);

	/// Whether the keyboard focus is here.
	fn has_focus(&self) -> bool;

	/// Moves the keyboard focus here.
	fn set_focus(&self);
}

impl Field for TextCtrl {
	fn text(&self) -> String {
		self.get_value()
	}

	fn caret(&self) -> usize {
		text_pos::to_char(&self.get_value(), self.get_insertion_point())
	}

	fn replace(&self, range: Range<usize>, with: &str) {
		let text = self.get_value();
		let from = text_pos::to_native(&text, range.start);
		Self::replace(self, from, text_pos::to_native(&text, range.end), with);
		self.set_insertion_point(from + text_pos::native_len(with));
	}

	fn has_focus(&self) -> bool {
		WxWidget::has_focus(self)
	}

	fn set_focus(&self) {
		WxWidget::set_focus(self);
	}
}

/// The suggestion list for one text box.
#[derive(Clone)]
pub struct Completer {
	inner: Rc<RefCell<Inner>>,
	field: Rc<dyn Field>,
	list: ListBox,
	panel: Panel,
	speak: Speak,
}

impl Completer {
	/// Offers suggestions in `field`, showing them in `list`, which is hidden until there are
	/// some, and laying `panel` out when it shows or hides. Each trigger comes with the
	/// suggestions already at hand for it, best first.
	///
	/// The caller forwards `field`'s text changes to [`Self::refresh`] and the dialog's
	/// `CHAR_HOOK` keys to [`Self::handle_key`], since Enter, Tab and Escape never reach the text
	/// box in a dialog. Dropping the returned timer stops searching, so keep it until `owner`
	/// closes.
	pub fn new<T: WxEvtHandler>(
		owner: &T,
		panel: Panel,
		field: impl Field + 'static,
		list: ListBox,
		triggers: Vec<(Trigger, Vec<Suggestion>)>,
		search: Option<Search>,
		speak: Speak,
	) -> (Self, Timer<T>) {
		let (results_tx, results_rx) = mpsc::channel();
		let (triggers, pools) = triggers.into_iter().map(|(t, s)| (t, s.into_iter().collect())).unzip();
		let inner = Inner {
			triggers,
			pools,
			search,
			results: HashMap::new(),
			requested: HashSet::new(),
			due: None,
			popup: None,
			dismissed_at: None,
			results_tx,
			results_rx,
		};
		let completer = Self { inner: Rc::new(RefCell::new(inner)), field: Rc::new(field), list, panel, speak };
		list.show(false);
		let clicked = completer.clone();
		list.on_selection_changed(move |_| {
			if let Some(index) = clicked.list.get_selection() {
				clicked.pick(index as usize);
			}
		});
		let timer = Timer::new(owner);
		let ticked = completer.clone();
		timer.on_tick(move |_| ticked.poll());
		timer.start(POLL_INTERVAL_MS, false);
		(completer, timer)
	}

	fn hide_list(&self) {
		if self.list.is_shown() {
			self.list.show(false);
			self.panel.layout();
		}
	}

	fn close(&self, mut inner: RefMut<'_, Inner>) {
		let was_open = inner.popup.take().is_some();
		drop(inner);
		if was_open {
			self.hide_list();
		}
	}

	/// Re-reads the text and opens, narrows or closes the list. Call it on every text change.
	pub fn refresh(&self) {
		let (text, caret) = (self.field.text(), self.field.caret());
		let focused = self.field.has_focus();
		// Busy means the change came from an edit made here, which is never typing.
		let Ok(mut s) = self.inner.try_borrow_mut() else { return };
		let Some((trigger, at, query)) = find_query(&s.triggers, &text, caret).filter(|_| focused) else {
			s.dismissed_at = None;
			s.due = None;
			self.close(s);
			return;
		};
		if s.dismissed_at == Some(at) {
			return;
		}
		s.dismissed_at = None;
		let query = query.to_lowercase();
		let key = (trigger, query.clone());
		if query.is_empty() || s.search.is_none() || s.requested.contains(&key) {
			s.due = None;
		} else if s.due.as_ref().is_none_or(|(t, due, _)| (*t, due) != (trigger, &query)) {
			s.due = Some((trigger, query.clone(), Instant::now()));
		}
		let matches = s.matches(trigger, &query);
		if matches.is_empty() {
			self.close(s);
			return;
		}
		let previous = s.popup.take().filter(|p| p.trigger == trigger);
		let opening = previous.is_none();
		let changed = previous.as_ref().is_none_or(|p| p.matches != matches);
		// Keep the highlight on the same suggestion while the list narrows or grows around it.
		let previous_entry = previous.as_ref().and_then(|p| p.matches.get(p.selected));
		let selected = previous_entry.and_then(|e| matches.iter().position(|m| m.text == e.text)).unwrap_or(0);
		let moved = previous_entry.is_none_or(|e| *e != matches[selected]);
		let rules = s.triggers[trigger];
		let popup = Popup { trigger, at, matches, selected };
		let announcement = popup.describe(&rules);
		let labels: Vec<String> = popup.matches.iter().map(|m| rules.label(m)).collect();
		s.popup = Some(popup);
		drop(s);

		if changed {
			self.list.clear();
			for label in &labels {
				self.list.append(label);
			}
			self.list.set_selection(u32::try_from(selected).unwrap_or(0), true);
			if !self.list.is_shown() {
				self.list.show(true);
				self.panel.layout();
			}
		}
		// Only when the highlighted suggestion changes, so a list that just grows doesn't repeat
		// itself on every keystroke.
		if opening {
			(self.speak)(&format!("{} suggestions. {announcement}", rules.name), Speech::Queue);
		} else if moved {
			(self.speak)(&announcement, Speech::Queue);
		}
	}

	/// Handles a key pressed while the text box has focus. Returns true when the key was used up
	/// here and should go no further.
	#[must_use]
	pub fn handle_key(&self, event: &KeyboardEvent) -> bool {
		let (shift, ctrl) = (event.shift_down(), event.control_down());
		if event.alt_down() || !self.field.has_focus() {
			return false;
		}
		let code = event.get_key_code();
		if ctrl && code == Some(WXK_SPACE) {
			if let Ok(mut s) = self.inner.try_borrow_mut() {
				s.dismissed_at = None;
			}
			self.refresh();
			if self.inner.try_borrow().is_ok_and(|s| s.popup.is_none()) {
				(self.speak)("No suggestions", Speech::Interrupt);
			}
			return true;
		}
		let Ok(mut s) = self.inner.try_borrow_mut() else { return false };
		let inner = &mut *s;
		let Some(popup) = inner.popup.as_mut() else { return false };
		match code {
			Some(WXK_UP | WXK_DOWN) if !shift && !ctrl => {
				let count = popup.matches.len();
				popup.selected = if code == Some(WXK_DOWN) {
					(popup.selected + 1) % count
				} else {
					(popup.selected + count - 1) % count
				};
				let selected = popup.selected;
				let announcement = popup.describe(&inner.triggers[popup.trigger]);
				drop(s);
				self.list.set_selection(u32::try_from(selected).unwrap_or(0), true);
				(self.speak)(&announcement, Speech::Interrupt);
				true
			}
			Some(WXK_RETURN | WXK_TAB) if !shift && !ctrl => {
				drop(s);
				self.accept();
				true
			}
			Some(WXK_ESCAPE) => {
				s.dismissed_at = Some(popup.at);
				self.close(s);
				(self.speak)("Suggestions closed", Speech::Interrupt);
				true
			}
			// Moving the caret sideways leaves the query being typed.
			Some(WXK_LEFT | WXK_RIGHT | WXK_HOME | WXK_END) => {
				self.close(s);
				false
			}
			_ => false,
		}
	}

	/// Replaces the sigil and query with the highlighted suggestion and a space.
	fn accept(&self) {
		let caret = self.field.caret();
		let Ok(mut s) = self.inner.try_borrow_mut() else { return };
		let Some(popup) = s.popup.take() else { return };
		let Some(entry) = popup.matches.get(popup.selected).cloned() else { return };
		// Set before the edit: the text change it fires must not reopen the list here.
		s.dismissed_at = Some(popup.at);
		s.due = None;
		let rules = s.triggers[popup.trigger];
		drop(s);

		self.hide_list();
		let insert = format!("{} ", rules.insert(&entry));
		self.field.replace(popup.at..caret.max(popup.at), &insert);
		(self.speak)(&rules.accepted(&entry), Speech::Interrupt);
	}

	/// A suggestion clicked in the list: picked as if highlighted and accepted.
	fn pick(&self, index: usize) {
		{
			let Ok(mut s) = self.inner.try_borrow_mut() else { return };
			match s.popup.as_mut() {
				Some(popup) if index < popup.matches.len() => popup.selected = index,
				_ => return,
			}
		}
		self.field.set_focus();
		self.accept();
	}

	/// Starts a search once typing has paused, and takes in any answers.
	fn poll(&self) {
		let mut arrived = false;
		{
			let Ok(mut s) = self.inner.try_borrow_mut() else { return };
			while let Ok((trigger, query, found)) = s.results_rx.try_recv() {
				s.pools[trigger].extend(found.iter().cloned());
				s.results.insert((trigger, query), found);
				arrived = true;
			}
			if let Some((trigger, query, _)) = s.due.take_if(|(_, _, since)| since.elapsed() >= SEARCH_DELAY)
				&& let Some(search) = s.search.clone()
			{
				s.requested.insert((trigger, query.clone()));
				let tx = s.results_tx.clone();
				thread::spawn(move || {
					let found = search(trigger, &query);
					let _ = tx.send((trigger, query, found));
				});
			}
		}
		if arrived {
			self.refresh();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn is_handle_char(c: char) -> bool {
		c.is_alphanumeric() || matches!(c, '_' | '.' | '-')
	}

	const MENTION: Trigger = Trigger {
		sigil: '@',
		name: "Mention",
		verb: "mentioned",
		is_query_char: is_handle_char,
		repeats: true,
		detail: Detail::Name,
	};

	const HASHTAG: Trigger = Trigger {
		sigil: '#',
		name: "Hashtag",
		verb: "added",
		is_query_char: |c| c.is_alphanumeric() || c == '_',
		repeats: false,
		detail: Detail::Note,
	};

	fn find(text: &str, caret: usize) -> Option<(usize, usize, String)> {
		find_query(&[MENTION, HASHTAG], text, caret)
	}

	#[test]
	fn finds_the_handle_being_typed() {
		assert_eq!(find("@", 1), Some((0, 0, String::new())));
		assert_eq!(find("hi @jan", 7), Some((0, 3, "jan".into())));
		assert_eq!(find("hi @jan@mastodon.soc", 20), Some((0, 3, "jan@mastodon.soc".into())));
		assert_eq!(find("(@ja", 4), Some((0, 1, "ja".into())));
		assert_eq!(find("mail a@b.com", 12), None);
		assert_eq!(find("@jan there", 10), None);
		assert_eq!(find("@jan there", 4), Some((0, 0, "jan".into())));
		assert_eq!(find("@jan\nx", 6), None);
		assert_eq!(find(&format!("@{}", "a".repeat(90)), 91), None);
	}

	#[test]
	fn finds_the_hashtag_being_typed() {
		assert_eq!(find("#", 1), Some((1, 0, String::new())));
		assert_eq!(find("I love #rus", 11), Some((1, 7, "rus".into())));
		assert_eq!(find("(#Rust_lang", 11), Some((1, 1, "Rust_lang".into())));
		assert_eq!(find("C#", 2), None);
		assert_eq!(find("#rust.lang", 10), None);
		assert_eq!(find("#rust done", 10), None);
		assert_eq!(find("@jan#x", 6), None);
	}

	#[test]
	fn matches_handles_and_name_words() {
		let jane = Suggestion::new("jane@mastodon.social", "Jane Doe");
		assert!(MENTION.matches(&jane, ""));
		assert!(MENTION.matches(&jane, "ja"));
		assert!(MENTION.matches(&jane, "jane@mas"));
		assert!(MENTION.matches(&jane, "doe"));
		assert!(!MENTION.matches(&jane, "doe@"));
		assert!(!MENTION.matches(&jane, "x"));
	}

	#[test]
	fn matches_notes_by_their_start_only() {
		let rust = Suggestion::new("RustLang", "12 people in the past 2 days");
		assert!(HASHTAG.matches(&rust, "rust"));
		assert!(!HASHTAG.matches(&rust, "lang"));
		assert!(!HASHTAG.matches(&rust, "12"));
	}

	#[test]
	fn pool_keeps_first_order_and_fills_in_details() {
		let pool: Pool = [Suggestion::new("a@x", ""), Suggestion::new("b@x", "Bee"), Suggestion::new("A@x", "Ay")]
			.into_iter()
			.collect();
		assert_eq!(pool.as_slice(), [Suggestion::new("a@x", "Ay"), Suggestion::new("b@x", "Bee")]);
	}

	#[test]
	fn names_go_first_and_notes_last() {
		assert_eq!(MENTION.label(&Suggestion::new("jan@x", "Jan")), "Jan (@jan@x)");
		assert_eq!(MENTION.spoken(&Suggestion::new("jan@x", "Jan")), "Jan, @jan@x");
		let rust = Suggestion::new("rust", "3 people in the past 2 days");
		assert_eq!(HASHTAG.label(&rust), "#rust (3 people in the past 2 days)");
		assert_eq!(HASHTAG.label(&Suggestion::new("rust", "")), "#rust");
	}

	#[test]
	fn says_the_name_once_inserted() {
		assert_eq!(MENTION.accepted(&Suggestion::new("jan@x", "Jan")), "Jan mentioned");
		assert_eq!(MENTION.accepted(&Suggestion::new("jan@x", "")), "@jan@x mentioned");
		assert_eq!(HASHTAG.accepted(&Suggestion::new("rust", "3 people")), "#rust added");
	}
}
