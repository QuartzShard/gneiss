//! Speech to text: Select opens the firmware's dictation screen, and the transcription, or why
//! there isn't one, replaces the text on screen.
//!
//! [`dictate_into`](UiQueue::dictate_into) runs the handler on the window's layout once dictation
//! ends, as a click handler runs. The transcription is only valid while the handler runs, so it
//! copies it into the text layer's [`HeapText`].
#![no_std]
#![no_main]
extern crate alloc;

use core::ffi::CStr;

use gneiss::{
	dictation::{DictationError, DictationStyle},
	prelude::*,
	ui::{
		Button, ClickKinds, HeapText, Layer, Layout, StaticWindow, TextAlignment, TextLayer,
		UiGuard, UiQueue, Window, WindowCtx,
		graphics::{Point, Rectangle, Size},
	},
};

static MAIN: StaticWindow<Main> = StaticWindow::new();

/// Space around the text.
const MARGIN: i32 = 8;

struct Main {
	text: TextLayer<HeapText>,
}

impl Layout for Main {
	fn load(ctx: &mut WindowCtx<'_>) -> Self {
		let mut root = ctx.root();
		let bounds = root.bounds();
		let mut text = TextLayer::new(Rectangle::new(
			Point::new(MARGIN, MARGIN),
			Size::new(
				bounds.size.width - 2 * MARGIN as u32,
				bounds.size.height - 2 * MARGIN as u32,
			),
		))
		.pbl_expect(c"text layer");
		text.set_text(HeapText::from("Press Select to dictate"))
			.set_alignment(TextAlignment::Center);
		root.add_child(&mut text);
		Self { text }
	}
}

fn dictated(
	main: Option<&mut Main>,
	_: &mut WindowCtx<'_>,
	outcome: Result<&CStr, DictationError>,
	_: &mut UiQueue<'_>,
) {
	if let Some(main) = main {
		main.text.set_text(match outcome {
			Ok(text) => HeapText::from(text),
			Err(error) => HeapText::from(error.message()),
		});
	}
}

#[gneiss::entry]
fn main(ui: &mut UiGuard) -> UiQueue<'_> {
	let mut main = Window::<Main>::new(None).pbl_expect(c"main window");
	main.set_click_handler(ui, Button::Select, ClickKinds::SINGLE, |_, _, _, queue| {
		queue.dictate_into(&MAIN, DictationStyle::default(), dictated);
	});
	MAIN.set(main);
	let mut queue = UiQueue::new(ui);
	queue.push(&MAIN, false);
	queue
}
