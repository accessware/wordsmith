//! An ordinary text box, one that checks spelling and completes @mentions and #hashtags, and a button to test Tab with.

use std::rc::Rc;

use live_region::Priority;
use windows::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;
use wordsmith::{
	completion::{Completer, Detail, Speech, Suggestion, Trigger},
	spelling::TextBox,
};
use wxdragon::{event::KeyboardEvent, prelude::*};

const MENTION: Trigger = Trigger {
	sigil: '@',
	name: "Mention",
	verb: "mentioned",
	is_query_char: |c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'),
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

const SAMPLE: &str = "This sentense has two mistaks.\nThis line is fine.\nThe last line is wrogn, too.";

fn main() {
	let _ = wxdragon::main(|_| {
		let frame = Frame::builder().with_title("Spelling example").with_size(Size::new(520, 420)).build();
		let panel = Panel::builder(&frame).build();
		let sizer = BoxSizer::builder(Orientation::Vertical).build();
		let plain_label = StaticText::builder(&panel).with_label("Ordinary text box:").build();
		let plain = TextCtrl::builder(&panel).with_style(TextCtrlStyle::MultiLine).build();
		plain.set_value(SAMPLE);
		let label = StaticText::builder(&panel).with_label("Text box that &checks spelling:").build();
		let checked = TextBox::new(&panel, "Text box that checks spelling");
		checked.set_value(SAMPLE);
		// Only for sighted users: focus stays in the text, and the highlighted suggestion is spoken.
		let suggestions = ListBox::builder(&panel).build();
		let speaker = StaticText::builder(&panel).with_label("").with_size(Size::new(0, 0)).build();
		speaker.show(false);
		live_region::set_live_region(&speaker);
		let line_label = StaticText::builder(&panel).with_label("&One line:").build();
		let line = TextBox::single_line(&panel, "One line");
		line.set_value("Anohter mistake");
		let close = Button::builder(&panel).with_label("Close").build();
		sizer.add(&plain_label, 0, SizerFlag::All, 8);
		sizer.add(&plain, 1, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&label, 0, SizerFlag::All, 8);
		sizer.add(&checked.panel(), 1, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&suggestions, 0, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&line_label, 0, SizerFlag::All, 8);
		sizer.add(&line.panel(), 0, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&close, 0, SizerFlag::All, 8);
		panel.set_sizer(sizer, true);
		let people = [("jane@example.social", "Jane Doe"), ("jamal@example.social", "Jamal"), ("quinn", "Quinn")];
		let tags = [("accessibility", "12 people in the past 2 days"), ("rust", "40 people in the past 2 days")];
		let list = |from: &[(&str, &str)]| from.iter().map(|&(text, detail)| Suggestion::new(text, detail)).collect();
		let speak = Rc::new(move |text: &str, how: Speech| {
			let priority = if how == Speech::Interrupt { Priority::High } else { Priority::Medium };
			live_region::announce_with_priority(speaker, text, priority);
		});
		let triggers = vec![(MENTION, list(&people)), (HASHTAG, list(&tags))];
		let (completer, timer) = Completer::new(&frame, panel, checked, suggestions, triggers, None, speak);
		let changed = completer.clone();
		checked.on_text_changed(move || changed.refresh());
		frame.bind_internal(EventType::CHAR_HOOK, move |event| {
			let _ = &timer;
			let key = KeyboardEvent::new(event);
			key.event.skip(!completer.handle_key(&key));
		});
		line.on_enter(move || {
			line.change_value("Enter used");
			line.set_caret_to_end();
			true
		});
		close.on_click(move |_| {
			frame.close(true);
		});
		if std::env::args().any(|a| a == "--probe") {
			// Starts with no keys held, whatever the user is holding as the probe runs.
			let _ = unsafe { SetKeyboardState(&[0; 256]) };
		}
		frame.show(true);
		checked.set_focus();
	});
}
