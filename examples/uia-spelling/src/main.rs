//! Prototype window: an ordinary text box, the prototype one, and a button to test Tab with.

mod edit;
mod spell;

use windows::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;
use wxdragon::prelude::*;

const SAMPLE: &str = "This sentense has two mistaks.\r\nThis line is fine.\r\nThe last line is wrogn, too.";

fn main() {
	let _ = wxdragon::main(|_| {
		let frame = Frame::builder().with_title("UIA spelling prototype").with_size(Size::new(520, 420)).build();
		let panel = Panel::builder(&frame).build();
		let sizer = BoxSizer::builder(Orientation::Vertical).build();
		let plain_label = StaticText::builder(&panel).with_label("Ordinary text box:").build();
		let plain = TextCtrl::builder(&panel).with_style(TextCtrlStyle::MultiLine).build();
		plain.set_value(&SAMPLE.replace("\r\n", "\n"));
		let label = StaticText::builder(&panel).with_label("Prototype text box:").build();
		let host = Panel::builder(&panel).build();
		let close = Button::builder(&panel).with_label("Close").build();
		sizer.add(&plain_label, 0, SizerFlag::All, 8);
		sizer.add(&plain, 1, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&label, 0, SizerFlag::All, 8);
		sizer.add(&host, 1, SizerFlag::Expand | SizerFlag::All, 8);
		sizer.add(&close, 0, SizerFlag::All, 8);
		panel.set_sizer(sizer, true);
		edit::create(host.get_handle().cast(), "Prototype text box", SAMPLE);
		close.on_click(move |_| {
			frame.close(true);
		});
		if std::env::args().any(|a| a == "--probe") {
			// Starts with no keys held, whatever the user is holding as the probe runs.
			let _ = unsafe { SetKeyboardState(&[0; 256]) };
		}
		frame.show(true);
		host.set_focus();
	});
}
