//! An ordinary text box, one that checks spelling, and a button to test Tab with.

use windows::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;
use wordsmith::spelling::TextBox;
use wxdragon::prelude::*;

const SAMPLE: &str = "This sentense has two mistaks.\nThis line is fine.\nThe last line is wrogn, too.";

fn main() {
	let _ = wxdragon::main(|_| {
		let frame = Frame::builder().with_title("Spelling example").with_size(Size::new(520, 420)).build();
		let panel = Panel::builder(&frame).build();
		let sizer = BoxSizer::builder(Orientation::Vertical).build();
		let plain_label = StaticText::builder(&panel).with_label("Ordinary text box:").build();
		let plain = TextCtrl::builder(&panel).with_style(TextCtrlStyle::MultiLine).build();
		plain.set_value(SAMPLE);
		let label = StaticText::builder(&panel).with_label("Text box that checks spelling:").build();
		let checked = TextBox::new(&panel, "Text box that checks spelling");
		checked.set_value(SAMPLE);
		let close = Button::builder(&panel).with_label("Close").build();
		sizer.add(&plain_label, 0, SizerFlag::All, 8);
		sizer.add(&plain, 1, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&label, 0, SizerFlag::All, 8);
		sizer.add(&checked.panel(), 1, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&close, 0, SizerFlag::All, 8);
		panel.set_sizer(sizer, true);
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
