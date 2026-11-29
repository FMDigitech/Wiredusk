use super::{ANSWER, Activation, Alert, DECLINE, NotificationHandle, notification};
use objc2::{
	AllocAnyThread, DefinedClass, MainThreadOnly, define_class, msg_send,
	rc::Retained,
	runtime::{AnyObject, ProtocolObject},
	sel,
};
use objc2_app_kit::{
	NSApplication, NSBackingStoreType, NSBezierPath, NSButton, NSColor, NSFont,
	NSFontWeightSemibold, NSImageScaling, NSImageView, NSLineBreakMode, NSPanel, NSScreen,
	NSStatusWindowLevel, NSTextAlignment, NSTextField, NSView, NSVisualEffectBlendingMode,
	NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior,
	NSWindowStyleMask,
};
use objc2_foundation::{
	MainThreadMarker, NSObject, NSObjectProtocol, NSOperationQueue, NSPoint, NSRect, NSSize,
	NSString, NSUUID, ns_string,
};
use objc2_user_notifications::{
	UNNotification, UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
	UNNotificationResponse, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use std::{
	cell::{Cell, RefCell},
	sync::{
		Mutex, OnceLock,
		atomic::{AtomicU64, Ordering},
	},
};

// One registration per alert type, owned by its handle. Removing a notification also
// drops the callback even if Notification Center never reports a response.
type Callback = Option<(String, Activation)>;
static CALLBACKS: Mutex<[Callback; 2]> = Mutex::new([None, None]);

type CallSlot = Option<(u64, Activation)>;
static ACTIVE_CALL: Mutex<CallSlot> = Mutex::new(None);
static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);

const PANEL_WIDTH: f64 = 388.0;
const PANEL_HEIGHT: f64 = 76.0;
const PANEL_RADIUS: f64 = 18.0;
const SCREEN_MARGIN_X: f64 = 14.0;
const SCREEN_MARGIN_Y: f64 = 12.0;
const BUTTON_HEIGHT: f64 = 30.0;
const BUTTON_MIN_WIDTH: f64 = 64.0;
const BUTTON_MAX_WIDTH: f64 = 98.0;
const BUTTON_PAD_X: f64 = 20.0;
const BUTTON_GAP: f64 = 8.0;

define_class!(
	#[unsafe(super(NSObject))]
	#[name = "SereinNotificationDelegate"]
	struct Delegate;

	unsafe impl NSObjectProtocol for Delegate {}

	unsafe impl UNUserNotificationCenterDelegate for Delegate {
		#[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
		fn present(
			&self,
			_center: &UNUserNotificationCenter,
			notification: &UNNotification,
			complete: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
		) {
			let mut options = UNNotificationPresentationOptions::Banner;
			if !notification
				.request()
				.content()
				.categoryIdentifier()
				.is_empty()
			{
				options |= UNNotificationPresentationOptions::List;
			}
			complete.call((options,));
		}

		#[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
		fn respond(
			&self,
			_center: &UNUserNotificationCenter,
			response: &UNNotificationResponse,
			complete: &block2::DynBlock<dyn Fn()>,
		) {
			let id = response.notification().request().identifier().to_string();
			let activation = CALLBACKS
				.lock()
				.expect("notification callbacks")
				.iter_mut()
				.find(|slot| slot.as_ref().is_some_and(|(current, _)| current == &id))
				.and_then(Option::take);
			if let Some((_, activation)) = activation {
				let button = response.actionIdentifier();
				// SAFETY: Apple provides this immutable NSString for the default action.
				let is_default = &*button == unsafe { UNNotificationDefaultActionIdentifier };
				let button = button.to_string();
				activation.clicked((!is_default).then_some(button.as_str()));
			}
			complete.call(());
		}
	}
);

#[derive(Clone, Copy)]
struct PillColor {
	red: f64,
	green: f64,
	blue: f64,
}

define_class!(
	#[unsafe(super = NSView)]
	#[name = "WireduskCallPillView"]
	#[thread_kind = MainThreadOnly]
	#[ivars = PillColor]
	struct PillView;

	impl PillView {
		#[unsafe(method(drawRect:))]
		fn draw_rect(&self, _dirty: NSRect) {
			let color = self.ivars();
			let bounds = self.bounds();
			let radius = bounds.size.height * 0.5;
			let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
				bounds, radius, radius,
			);
			NSColor::colorWithRed_green_blue_alpha(color.red, color.green, color.blue, 1.0)
				.setFill();
			path.fill();
		}
	}
);

impl PillView {
	fn new(mtm: MainThreadMarker, frame: NSRect, color: PillColor) -> Retained<Self> {
		let view = Self::alloc(mtm).set_ivars(color);
		// SAFETY: NSView's designated initializer is initWithFrame:.
		unsafe { msg_send![super(view), initWithFrame: frame] }
	}
}

define_class!(
	#[unsafe(super = NSObject)]
	#[name = "WireduskCallBannerTarget"]
	#[thread_kind = MainThreadOnly]
	struct BannerTarget;

	unsafe impl NSObjectProtocol for BannerTarget {}

	impl BannerTarget {
		#[unsafe(method(openCall:))]
		fn open_call(&self, _sender: &AnyObject) {
			trigger_call_action(None);
		}

		#[unsafe(method(answerCall:))]
		fn answer_call(&self, _sender: &AnyObject) {
			trigger_call_action(Some(ANSWER));
		}

		#[unsafe(method(declineCall:))]
		fn decline_call(&self, _sender: &AnyObject) {
			trigger_call_action(Some(DECLINE));
		}
	}
);

impl BannerTarget {
	fn new(mtm: MainThreadMarker) -> Retained<Self> {
		let target = Self::alloc(mtm).set_ivars(());
		// SAFETY: NSObject's designated initializer is init.
		unsafe { msg_send![super(target), init] }
	}
}

struct CallBanner {
	panel: Retained<NSPanel>,
	target: Retained<BannerTarget>,
	shown_id: Cell<u64>,
}

thread_local! {
	static CALL_BANNER: RefCell<Option<CallBanner>> = const { RefCell::new(None) };
}

fn trigger_call_action(action: Option<&str>) {
	let Some(mtm) = MainThreadMarker::new() else {
		return;
	};
	hide_panel_on_main(None);
	let activation = ACTIVE_CALL.lock().expect("active call").take();
	if let Some((_, activation)) = activation {
		if action != Some(DECLINE) {
			#[allow(deprecated)]
			NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
		}
		activation.clicked(action);
	}
}

fn hide_panel_on_main(only_id: Option<u64>) {
	CALL_BANNER.with(|slot| {
		let borrow = slot.borrow();
		let Some(banner) = borrow.as_ref() else {
			return;
		};
		if let Some(id) = only_id
			&& banner.shown_id.get() != id
		{
			return;
		}
		banner.shown_id.set(0);
		banner.panel.orderOut(None);
	});
}

fn run_on_main(task: impl FnOnce() + Send + 'static) {
	let task = Mutex::new(Some(task));
	let block = block2::RcBlock::new(move || {
		if let Some(task) = task.lock().expect("main task").take() {
			task();
		}
	});
	// SAFETY: `task` is `Send + 'static`, invoked once on the main operation queue.
	unsafe {
		NSOperationQueue::mainQueue().addOperationWithBlock(&block);
	}
}

fn banner_frame(mtm: MainThreadMarker) -> NSRect {
	let visible = NSScreen::screens(mtm)
		.firstObject()
		.or_else(|| NSScreen::mainScreen(mtm))
		.map(|screen| screen.visibleFrame())
		.unwrap_or_else(|| NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1280.0, 800.0)));
	NSRect::new(
		NSPoint::new(
			visible.origin.x + visible.size.width - PANEL_WIDTH - SCREEN_MARGIN_X,
			visible.origin.y + visible.size.height - PANEL_HEIGHT - SCREEN_MARGIN_Y,
		),
		NSSize::new(PANEL_WIDTH, PANEL_HEIGHT),
	)
}

fn measure_button_width(mtm: MainThreadMarker, text: &str, font: &NSFont) -> f64 {
	let probe = NSTextField::labelWithString(&NSString::from_str(text), mtm);
	probe.setFont(Some(font));
	probe.sizeToFit();
	(probe.frame().size.width + BUTTON_PAD_X).clamp(BUTTON_MIN_WIDTH, BUTTON_MAX_WIDTH)
}

fn make_pill_button(
	mtm: MainThreadMarker,
	frame: NSRect,
	title: &str,
	font: &NSFont,
	color: PillColor,
	target: &BannerTarget,
	action: objc2::runtime::Sel,
) -> Retained<NSView> {
	let pill = PillView::new(mtm, frame, color);
	let label_height = 17.0;
	let label_frame = NSRect::new(
		NSPoint::new(6.0, (frame.size.height - label_height) * 0.5 + 1.0),
		NSSize::new(frame.size.width - 12.0, label_height),
	);
	let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
	label.setFrame(label_frame);
	label.setFont(Some(font));
	label.setTextColor(Some(&NSColor::whiteColor()));
	label.setAlignment(NSTextAlignment::Center);
	label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
	label.setMaximumNumberOfLines(1);
	pill.addSubview(&label);

	// Transparent NSButton on top handles clicks cleanly inside a non-activating panel.
	// SAFETY: `target` implements `action` with the standard `id` sender parameter.
	let button = unsafe {
		NSButton::buttonWithTitle_target_action(ns_string!(""), Some(target), Some(action), mtm)
	};
	button.setBordered(false);
	button.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), frame.size));
	pill.addSubview(&button);

	Retained::into_super(pill)
}

fn show_call_banner_on_main(
	call_id: u64,
	title: &str,
	conversation: &str,
	answer: &str,
	decline: &str,
) {
	let Some(mtm) = MainThreadMarker::new() else {
		return;
	};
	let still_active = ACTIVE_CALL
		.lock()
		.expect("active call")
		.as_ref()
		.is_some_and(|(id, _)| *id == call_id);
	if !still_active {
		return;
	}

	CALL_BANNER.with(|slot| {
		let mut borrow = slot.borrow_mut();
		let banner = borrow.get_or_insert_with(|| {
			let frame = banner_frame(mtm);
			let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
				NSPanel::alloc(mtm),
				frame,
				NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
				NSBackingStoreType::Buffered,
				false,
			);
			panel.setFloatingPanel(true);
			panel.setWorksWhenModal(true);
			panel.setHidesOnDeactivate(false);
			panel.setMovable(false);
			panel.setOpaque(false);
			panel.setBackgroundColor(Some(&NSColor::clearColor()));
			panel.setHasShadow(true);
			panel.setLevel(NSStatusWindowLevel);
			panel.setCollectionBehavior(
				NSWindowCollectionBehavior::CanJoinAllSpaces
					| NSWindowCollectionBehavior::FullScreenAuxiliary
					| NSWindowCollectionBehavior::Stationary
					| NSWindowCollectionBehavior::IgnoresCycle,
			);
			// SAFETY: AppKit panel stays retained by CALL_BANNER across shows/hides.
			unsafe { panel.setReleasedWhenClosed(false) };

			CallBanner {
				panel,
				target: BannerTarget::new(mtm),
				shown_id: Cell::new(0),
			}
		});

		let frame = banner_frame(mtm);
		banner.panel.setFrame_display(frame, false);
		let bounds = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
		let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), bounds);
		effect.setMaterial(NSVisualEffectMaterial::Popover);
		effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
		effect.setState(NSVisualEffectState::Active);
		effect.setWantsLayer(true);
		// SAFETY: `wantsLayer = true` ensures a CALayer backing exists on NSView.
		unsafe {
			let layer: *mut AnyObject = msg_send![&*effect, layer];
			if !layer.is_null() {
				let _: () = msg_send![layer, setCornerRadius: PANEL_RADIUS];
				let _: () = msg_send![layer, setMasksToBounds: true];
			}
		}

		// Background hit area opens the conversation without taking focus away unless clicked.
		// SAFETY: `banner.target` implements `openCall:`.
		let open_button = unsafe {
			NSButton::buttonWithTitle_target_action(
				ns_string!(""),
				Some(&*banner.target),
				Some(sel!(openCall:)),
				mtm,
			)
		};
		open_button.setBordered(false);
		open_button.setFrame(bounds);
		effect.addSubview(&open_button);

		if let Some(app_icon) = NSApplication::sharedApplication(mtm).applicationIconImage() {
			let icon = NSImageView::imageViewWithImage(&app_icon, mtm);
			icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
			icon.setFrame(NSRect::new(
				NSPoint::new(14.0, (PANEL_HEIGHT - 40.0) * 0.5),
				NSSize::new(40.0, 40.0),
			));
			effect.addSubview(&icon);
		}

		// SAFETY: `NSFontWeightSemibold` is an immutable AppKit constant.
		let button_font = NSFont::systemFontOfSize_weight(12.5, unsafe { NSFontWeightSemibold });
		let answer_width = measure_button_width(mtm, answer, &button_font);
		let decline_width = measure_button_width(mtm, decline, &button_font);
		let button_y = (PANEL_HEIGHT - BUTTON_HEIGHT) * 0.5;
		let answer_x = PANEL_WIDTH - SCREEN_MARGIN_X - answer_width;
		let decline_x = answer_x - BUTTON_GAP - decline_width;

		let text_left = 64.0;
		let text_width = (decline_x - text_left - 10.0).max(60.0);

		let name_label = NSTextField::labelWithString(&NSString::from_str(conversation), mtm);
		name_label.setFrame(NSRect::new(
			NSPoint::new(text_left, 40.0),
			NSSize::new(text_width, 20.0),
		));
		name_label.setFont(Some(&NSFont::boldSystemFontOfSize(13.5)));
		name_label.setTextColor(Some(&NSColor::labelColor()));
		name_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
		name_label.setMaximumNumberOfLines(1);
		effect.addSubview(&name_label);

		let subtitle_label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
		subtitle_label.setFrame(NSRect::new(
			NSPoint::new(text_left, 19.0),
			NSSize::new(text_width, 18.0),
		));
		subtitle_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
		subtitle_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
		subtitle_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
		subtitle_label.setMaximumNumberOfLines(1);
		effect.addSubview(&subtitle_label);

		let decline_view = make_pill_button(
			mtm,
			NSRect::new(
				NSPoint::new(decline_x, button_y),
				NSSize::new(decline_width, BUTTON_HEIGHT),
			),
			decline,
			&button_font,
			PillColor {
				red: 1.0,
				green: 0.231,
				blue: 0.188,
			},
			&banner.target,
			sel!(declineCall:),
		);
		effect.addSubview(&decline_view);

		let answer_view = make_pill_button(
			mtm,
			NSRect::new(
				NSPoint::new(answer_x, button_y),
				NSSize::new(answer_width, BUTTON_HEIGHT),
			),
			answer,
			&button_font,
			PillColor {
				red: 0.188,
				green: 0.820,
				blue: 0.345,
			},
			&banner.target,
			sel!(answerCall:),
		);
		effect.addSubview(&answer_view);

		banner.panel.setContentView(Some(&effect));
		banner.shown_id.set(call_id);
		banner.panel.orderFrontRegardless();
	});
}

pub(super) fn install() {
	static DELEGATE: OnceLock<Retained<Delegate>> = OnceLock::new();
	// SAFETY: the subclass has no ivars and uses NSObject's designated initializer.
	let delegate = DELEGATE
		.get_or_init(|| unsafe { objc2::msg_send![super(Delegate::alloc().set_ivars(())), init] });
	UNUserNotificationCenter::currentNotificationCenter()
		.setDelegate(Some(ProtocolObject::from_ref(&**delegate)));
}

pub(super) fn show(alert: &Alert, activation: Activation) -> Result<NotificationHandle, ()> {
	if let Some([answer, decline]) = &alert.buttons {
		let call_id = NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed);
		*ACTIVE_CALL.lock().expect("active call") = Some((call_id, activation));
		let title = alert.title.to_string();
		let conversation = alert.body.to_string();
		let answer = answer.to_string();
		let decline = decline.to_string();
		run_on_main(move || {
			show_call_banner_on_main(call_id, &title, &conversation, &answer, &decline);
		});
		return Ok(NotificationHandle {
			close: Box::new(move || {
				let mut active = ACTIVE_CALL.lock().expect("active call");
				if active.as_ref().is_some_and(|(id, _)| *id == call_id) {
					*active = None;
				}
				drop(active);
				run_on_main(move || hide_panel_on_main(Some(call_id)));
			}),
		});
	}

	let id = NSUUID::new().UUIDString().to_string();
	let native = mac_usernotifications::Notification::from(&notification(alert)).id(&id);
	CALLBACKS.lock().expect("notification callbacks")[0] = Some((id.clone(), activation));
	let close = move || {
		CALLBACKS.lock().expect("notification callbacks")[0] = None;
		futures_lite::future::block_on(mac_usernotifications::cancel_pending(&id));
		futures_lite::future::block_on(mac_usernotifications::close_delivered(&id));
	};
	if futures_lite::future::block_on(mac_usernotifications::send(native)).is_err() {
		close();
		return Err(());
	}
	Ok(NotificationHandle {
		close: Box::new(close),
	})
}
