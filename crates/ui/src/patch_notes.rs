//! What's-new notes shown once after an update, like the official client's start-up dialog, and
//! again whenever the owner opens them from Settings → Updates.
//!
//! The notes are release text, not interface strings, so they stay in English and outside the
//! language catalogs. Bump [`REVISION`] whenever [`SECTIONS`] changes: every install that saved a
//! lower number sees the dialog once more, and the desktop persists the number it was shown at.

use crate::{design, dialog, icons};
use egui::RichText;

/// Revision of [`SECTIONS`]. A saved revision below this shows the dialog.
pub const REVISION: u32 = 2;

struct Section {
	title: &'static str,
	items: &'static [&'static str],
}

const SECTIONS: &[Section] = &[
	Section {
		title: "Welcome to Wiredusk",
		items: &[
			"Serein is now Wiredusk, with a new name, icon and violet palette.",
			"Wiredusk is an unofficial fork of Serein, the native Rust client for Discord. It keeps \
			 the MIT and Apache-2.0 licences and credits the original contributors. It is not \
			 affiliated with or endorsed by Discord.",
			"It keeps its own saved login and data folder, so sign in once. Your Discord account \
			 is unchanged.",
			"For now Wiredusk concentrates on macOS, Intel and Apple Silicon. On Windows and Linux \
			 use the original Serein releases.",
		],
	},
	Section {
		title: "Built for Hackintosh",
		items: &[
			"Wiredusk is tuned for Hackintosh and Intel Macs, including builds with AMD processors \
			 and graphics cards, where Discord's own app does not use hardware encoding for \
			 screen sharing.",
			"Screen sharing and the camera use VideoToolbox hardware encoding where your GPU \
			 provides it. Pictures are pipelined, so a 1440p60 share is not held back by the \
			 encoder.",
			"Results depend on your GPU, macOS version and drivers, and not every configuration \
			 has been tested. Please report what you see.",
		],
	},
	Section {
		title: "Screen sharing and calls",
		items: &[
			"Share above 1080p on macOS: the quality choice is fitted to the window or screen \
			 you pick.",
			"Shares open at 7 Mbps, climb while the connection stays clean and top out at \
			 10 Mbps, so dragging a window no longer makes the picture stutter.",
			"The camera offers 60 fps, and Deafen sits beside the microphone in the call bar.",
			"Diagnostic reports show where each stage of a screen share drops pictures.",
			"Streams name their codec and engine, such as H.264 · hardware or H.264 · software, \
			 on your own share and on streams you watch.",
			"These notes stay available: open Settings → Updates → What's new to read them again.",
		],
	},
	Section {
		title: "From Serein upstream",
		items: &[
			"Search can filter by calendar date.",
			"Server tags appear beside message authors.",
			"Add friends to an existing group DM.",
			"Toggle spoilers on files before you send them, and open a staged image full size \
			 from its thumbnail.",
			"Native DeepFilterNet noise suppression, chosen automatically.",
			"Global single-key voice shortcuts, navigation shortcuts and a push-to-talk release \
			 delay.",
			"Your AirPods keep their active output format on macOS.",
			"Smoother video: attachment, stream and camera frames are shown without a full \
			 interface pass.",
			"Extensions can add layouts and start screens.",
			"Smaller fixes for pasting, downloads and attachments.",
		],
	},
];

/// Draws the dialog. Returns true once it was dismissed, which counts as having seen it.
pub fn show(ctx: &egui::Context) -> bool {
	let mut done = false;
	let response = dialog::Dialog::new("patch-notes", "What's new in Wiredusk")
		.subtitle(concat!("Version ", env!("CARGO_PKG_VERSION")))
		.icon(icons::Icon::Serein)
		.width(540.0)
		.show(ctx, |d| {
			d.scroll(190.0, |ui| {
				let colors = design::palette(ui);
				for (index, section) in SECTIONS.iter().enumerate() {
					if index > 0 {
						ui.add_space(14.0);
					}
					ui.label(
						RichText::new(section.title)
							.size(15.0)
							.strong()
							.color(colors.text_strong),
					);
					ui.add_space(4.0);
					for item in section.items {
						ui.horizontal_top(|ui| {
							ui.label(RichText::new("•").size(14.0).color(colors.accent));
							ui.add(
								egui::Label::new(
									RichText::new(*item).size(14.0).color(colors.text),
								)
								.wrap(),
							);
						});
					}
				}
			});
			d.footer(|ui| {
				if dialog::action(ui, "Got it", dialog::Action::Primary).clicked() {
					done = true;
				}
			});
		});
	done || response.close
}
