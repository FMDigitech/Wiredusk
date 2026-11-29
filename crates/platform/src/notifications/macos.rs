use super::{ANSWER, Activation, Alert, DECLINE, NotificationHandle, notification};
use objc2::{AnyThread, define_class, rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{NSObject, NSObjectProtocol, NSUUID};
use objc2_user_notifications::{
	UNNotification, UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
	UNNotificationResponse, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use std::sync::{Mutex, OnceLock};

// One registration per alert type, owned by its handle. Removing a notification also
// drops the callback even if Notification Center never reports a response.
type Callback = Option<(String, Activation)>;
static CALLBACKS: Mutex<[Callback; 2]> = Mutex::new([None, None]);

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

pub(super) fn install() {
	static DELEGATE: OnceLock<Retained<Delegate>> = OnceLock::new();
	// SAFETY: the subclass has no ivars and uses NSObject's designated initializer.
	let delegate = DELEGATE
		.get_or_init(|| unsafe { objc2::msg_send![super(Delegate::alloc().set_ivars(())), init] });
	UNUserNotificationCenter::currentNotificationCenter()
		.setDelegate(Some(ProtocolObject::from_ref(&**delegate)));
}

pub(super) fn show(alert: &Alert, activation: Activation) -> Result<NotificationHandle, ()> {
	let id = NSUUID::new().UUIDString().to_string();
	let mut native = mac_usernotifications::Notification::from(&notification(alert)).id(&id);
	if let Some([answer, decline]) = &alert.buttons {
		use mac_usernotifications::Action;
		native = native
			.action(Action::button(ANSWER, answer.as_ref()).requires_authentication())
			.action(Action::button(DECLINE, decline.as_ref()));
	}
	let slot = usize::from(alert.buttons.is_some());
	CALLBACKS.lock().expect("notification callbacks")[slot] = Some((id.clone(), activation));
	let close = move || {
		CALLBACKS.lock().expect("notification callbacks")[slot] = None;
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
