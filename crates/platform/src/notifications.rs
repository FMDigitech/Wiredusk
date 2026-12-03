//! Device-preference-controlled OS alerts. Text is bounded before reaching this worker.
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicU64, Ordering},
	mpsc::{self, Receiver, SyncSender},
};

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;
#[cfg(target_os = "windows")]
mod windows_toast;

struct NotificationHandle {
	#[cfg(not(any(target_os = "windows", target_os = "macos")))]
	response: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>,
	close: Box<dyn FnOnce()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallTarget {
	pub session: u64,
	pub channel: model::Id,
	pub attempt: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallAction {
	Open,
	Answer,
	Decline,
}

const ANSWER: &str = "answer";
const DECLINE: &str = "decline";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
	Channel(model::Id),
	Call(CallTarget, CallAction),
}

struct Activation {
	send: SyncSender<(u64, Action)>,
	generation: u64,
	channel: Option<model::Id>,
	call: Option<CallTarget>,
	wake: Arc<dyn Fn() + Send + Sync>,
	restore: Arc<dyn Fn() + Send + Sync>,
}
impl Activation {
	fn clicked(&self, button: Option<&str>) {
		let action = match (self.call, button) {
			(Some(call), Some(ANSWER)) => Some(Action::Call(call, CallAction::Answer)),
			(Some(call), Some(DECLINE)) => Some(Action::Call(call, CallAction::Decline)),
			(Some(call), None) => Some(Action::Call(call, CallAction::Open)),
			(None, None) => self.channel.map(Action::Channel),
			_ => None,
		};
		if let Some(action) = action
			&& self.send.try_send((self.generation, action)).is_ok()
		{
			// On compositors such as Hyprland, a parked window needs to be mapped
			// before its event loop will process even a background action.
			(self.restore)();
			(self.wake)();
		}
	}
}

// Eight bounded commands; overflow drops an alert, never message state.
const QUEUE_ITEMS: usize = 8;
const GENERIC_BODY: &str = "You have a new message.";
const TITLE_BYTES: usize = 256;
const BODY_BYTES: usize = 512;
const IMAGE_PATH_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
	Disabled,
	Enabling,
	Ready,
	Denied,
	Unavailable,
	QueueFull,
}

impl Status {
	pub fn label(self) -> &'static str {
		match self {
			Self::Disabled => "System notifications are off in Wiredusk settings.",
			Self::Enabling => "Checking system notification permission…",
			Self::Ready => "",
			Self::Denied => "System notifications are disabled in your OS settings.",
			Self::QueueFull => {
				"Notification queue full; an alert was skipped. Unread indicators are retained."
			}
			Self::Unavailable => {
				#[cfg(target_os = "macos")]
				{
					"System notifications unavailable. Run the packaged Wiredusk.app and check System Settings > Notifications."
				}
				#[cfg(target_os = "windows")]
				{
					"System notifications unavailable. Register the packaged Start Menu shortcut with install-notifications.ps1 and check Windows notification settings."
				}
				#[cfg(not(any(target_os = "macos", target_os = "windows")))]
				{
					"System notifications unavailable. Check your desktop notification service and settings."
				}
			}
		}
	}
}

#[derive(Clone)]
struct Alert {
	title: Box<str>,
	body: Box<str>,
	image_path: Option<Box<str>>,
	buttons: Option<[Box<str>; 2]>,
}

/// Labels supplied by the active application locale.
pub struct CallNotice {
	pub title: String,
	pub conversation: String,
	pub answer: String,
	pub decline: String,
}

type Incoming = Arc<Mutex<Option<(CallTarget, Alert)>>>;

struct Command {
	generation: u64,
	channel: Option<model::Id>,
	alert: Option<Alert>,
}

/// Created without OS calls or a thread. The worker starts only when the device setting is enabled.
pub struct Notifications {
	activated: Receiver<(u64, Action)>,
	activation_send: SyncSender<(u64, Action)>,
	send: Option<SyncSender<Command>>,
	incoming: Incoming,
	generation: Arc<AtomicU64>,
	status: Arc<AtomicU64>,
	wake: Arc<dyn Fn() + Send + Sync>,
	restore: Arc<dyn Fn() + Send + Sync>,
}

impl Notifications {
	/// `restore` runs on the notification thread when a click needs the window shown; a hidden
	/// window may receive no frames until then.
	pub fn new(
		wake: impl Fn() + Send + Sync + 'static,
		restore: impl Fn() + Send + Sync + 'static,
	) -> Self {
		let (activation_send, activated) = mpsc::sync_channel(QUEUE_ITEMS);
		Self {
			activated,
			activation_send,
			send: None,
			incoming: Arc::default(),
			generation: Arc::new(AtomicU64::new(0)),
			status: Arc::new(AtomicU64::new(0)),
			wake: Arc::new(wake),
			restore: Arc::new(restore),
		}
	}

	/// Enable for this session only. macOS may ask for OS permission; never blocks rendering.
	pub fn set_enabled(&mut self, enabled: bool) {
		if (self.generation.load(Ordering::Acquire) & 1 != 0) == enabled {
			return;
		}
		let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
		if !enabled {
			*self.incoming.lock().expect("incoming notification") = None;
		}
		self.status.store(
			encoded(
				generation,
				if enabled {
					Status::Enabling
				} else {
					Status::Disabled
				},
			),
			Ordering::Release,
		);
		if enabled && self.send.is_none() {
			let (send, receive) = mpsc::sync_channel(QUEUE_ITEMS);
			let current = Arc::clone(&self.generation);
			let status = Arc::clone(&self.status);
			let wake = Arc::clone(&self.wake);
			let restore = Arc::clone(&self.restore);
			let activated = self.activation_send.clone();
			let incoming = Arc::clone(&self.incoming);
			if std::thread::Builder::new()
				.name("serein-notifications".into())
				.spawn(move || worker(receive, current, status, wake, restore, activated, incoming))
				.is_err()
			{
				self.status
					.store(encoded(generation, Status::Unavailable), Ordering::Release);
				return;
			}
			self.send = Some(send);
		}
		self.refresh_worker();
	}

	/// Cancel queued alerts and close the outstanding alert where supported. OS history may remain.
	pub fn clear(&mut self) {
		self.set_enabled(false);
	}

	/// Invalidate pending/outstanding alerts after read, mute, DND or connection changes.
	/// Retains the session opt-in and does not request OS authorization again.
	pub fn dismiss(&mut self) {
		let result = match self.status() {
			Status::QueueFull => Status::Ready,
			result => result,
		};
		let generation = self.generation.fetch_add(2, Ordering::AcqRel) + 2;
		self.status
			.store(encoded(generation, result), Ordering::Release);
		self.refresh_worker();
	}

	/// One replaceable call slot. Any queued command also wakes the worker to read it.
	pub fn set_incoming_call(
		&self,
		target: Option<CallTarget>,
		notice: impl FnOnce(CallTarget) -> CallNotice,
	) {
		let mut incoming = self.incoming.lock().expect("incoming notification");
		if incoming.as_ref().map(|(target, _)| *target) == target {
			return;
		}
		*incoming = target.map(|target| {
			let notice = notice(target);
			(
				target,
				Alert {
					title: bounded(&notice.title, TITLE_BYTES),
					body: bounded(&notice.conversation, BODY_BYTES),
					image_path: None,
					buttons: Some([
						bounded(&notice.answer, TITLE_BYTES),
						bounded(&notice.decline, TITLE_BYTES),
					]),
				},
			)
		});
		drop(incoming);
		self.refresh_worker();
	}

	pub fn clear_incoming_call(&self) {
		let previous = self.incoming.lock().expect("incoming notification").take();
		if previous.is_some() {
			self.refresh_worker();
		}
	}

	fn refresh_worker(&self) {
		if let Some(send) = &self.send {
			let _ = send.try_send(Command {
				generation: self.generation.load(Ordering::Acquire),
				channel: None,
				alert: None,
			});
		}
	}

	/// Queue a privacy-preserving generic alert. False means disabled, unavailable or overloaded.
	pub fn notify(&self) -> bool {
		self.enqueue(Alert {
			title: "Wiredusk".into(),
			body: GENERIC_BODY.into(),
			image_path: None,
			buttons: None,
		})
	}
	pub fn notify_message(&self, title: String, body: String, image_path: Option<String>) -> bool {
		self.message(None, title, body, image_path)
	}
	pub fn notify_channel(
		&self,
		channel: model::Id,
		title: String,
		body: String,
		image_path: Option<String>,
	) -> bool {
		self.message(Some(channel), title, body, image_path)
	}
	pub fn take_activation(&self) -> Option<Action> {
		let current = self.generation.load(Ordering::Acquire);
		let incoming = self.incoming.lock().expect("incoming notification");
		self.activated.try_iter().find_map(|(generation, action)| {
			(current & 1 != 0
				&& match action {
					Action::Channel(_) => current == generation,
					Action::Call(target, _) => {
						incoming.as_ref().is_some_and(|(now, _)| *now == target)
					}
				})
			.then_some(action)
		})
	}
	fn message(
		&self,
		channel: Option<model::Id>,
		title: String,
		body: String,
		image_path: Option<String>,
	) -> bool {
		if title.len() > TITLE_BYTES
			|| body.len() > BODY_BYTES
			|| image_path
				.as_ref()
				.is_some_and(|path| path.len() > IMAGE_PATH_BYTES)
		{
			return false;
		}
		self.enqueue_channel(
			Alert {
				title: title.into_boxed_str(),
				body: body.into_boxed_str(),
				image_path: image_path.map(String::into_boxed_str),
				buttons: None,
			},
			channel,
		)
	}
	fn enqueue(&self, alert: Alert) -> bool {
		self.enqueue_channel(alert, None)
	}
	fn enqueue_channel(&self, alert: Alert, channel: Option<model::Id>) -> bool {
		if !matches!(self.status(), Status::Ready | Status::QueueFull) {
			return false;
		}
		let generation = self.generation.load(Ordering::Acquire);
		let Some(send) = &self.send else { return false };
		match send.try_send(Command {
			generation,
			channel,
			alert: Some(alert),
		}) {
			Ok(()) => true,
			Err(error) => {
				let status = match error {
					mpsc::TrySendError::Full(_) => Status::QueueFull,
					mpsc::TrySendError::Disconnected(_) => Status::Unavailable,
				};
				self.status
					.store(encoded(generation, status), Ordering::Release);
				false
			}
		}
	}

	pub fn status(&self) -> Status {
		let generation = self.generation.load(Ordering::Acquire);
		let value = self.status.load(Ordering::Acquire);
		if value >> 8 != generation {
			return if generation & 1 == 0 {
				Status::Disabled
			} else {
				Status::Enabling
			};
		}
		match value & 255 {
			0 => Status::Disabled,
			1 => Status::Enabling,
			2 => Status::Ready,
			3 => Status::Denied,
			5 => Status::QueueFull,
			_ => Status::Unavailable,
		}
	}
}

fn bounded(text: &str, bytes: usize) -> Box<str> {
	text[..text.floor_char_boundary(bytes)].into()
}

impl Drop for Notifications {
	fn drop(&mut self) {
		self.clear();
		// Dropping the sole sender wakes the worker; never join an OS call on the UI thread.
	}
}

fn encoded(generation: u64, status: Status) -> u64 {
	(generation << 8) | status as u64
}

fn worker(
	receive: Receiver<Command>,
	current: Arc<AtomicU64>,
	status: Arc<AtomicU64>,
	wake: Arc<dyn Fn() + Send + Sync>,
	restore: Arc<dyn Fn() + Send + Sync>,
	activated: SyncSender<(u64, Action)>,
	incoming: Incoming,
) {
	let mut generation = 0;
	let mut outcome = Status::Disabled;
	let mut message = None;
	let mut call = None;
	let mut shown_call = None;
	loop {
		#[cfg(not(any(target_os = "windows", target_os = "macos")))]
		let waiting = poll_response(&mut message) | poll_response(&mut call);
		#[cfg(any(target_os = "windows", target_os = "macos"))]
		let waiting = false;
		let command = if waiting {
			match receive.recv_timeout(std::time::Duration::from_millis(100)) {
				Ok(command) => command,
				Err(mpsc::RecvTimeoutError::Timeout) => continue,
				Err(mpsc::RecvTimeoutError::Disconnected) => break,
			}
		} else {
			let Ok(command) = receive.recv() else { break };
			command
		};
		let active = current.load(Ordering::Acquire);
		if active != generation {
			close(&mut message);
			let was_enabled = generation & 1 != 0;
			generation = active;
			outcome = if generation & 1 == 0 {
				close(&mut call);
				shown_call = None;
				Status::Disabled
			} else if !was_enabled
				|| status.load(Ordering::Acquire) == encoded(generation, Status::Enabling)
			{
				authorize()
			} else {
				outcome
			};
			publish(&status, generation, outcome);
			wake();
		}
		{
			let pending = incoming.lock().expect("incoming notification");
			let target = pending.as_ref().map(|(target, _)| *target);
			if target != shown_call {
				let next = pending.clone();
				drop(pending);
				close(&mut call);
				shown_call = None;
				if outcome == Status::Ready
					&& let Some((target, alert)) = next
				{
					shown_call = Some(target);
					call = show(
						&alert,
						Activation {
							send: activated.clone(),
							generation,
							channel: None,
							call: Some(target),
							wake: Arc::clone(&wake),
							restore: Arc::clone(&restore),
						},
					)
					.ok();
				}
			}
		}
		if outcome != Status::Ready
			|| command.alert.is_none()
			|| command.generation != generation
			|| current.load(Ordering::Acquire) != generation
		{
			continue;
		}
		// One message and one call may remain outstanding independently.
		close(&mut message);
		let activation = Activation {
			send: activated.clone(),
			generation,
			channel: command.channel,
			call: None,
			wake: Arc::clone(&wake),
			restore: Arc::clone(&restore),
		};
		let result = match show(command.alert.as_ref().expect("checked above"), activation) {
			Ok(handle) => {
				message = Some(handle);
				Status::Ready
			}
			Err(()) => Status::Unavailable,
		};
		if current.load(Ordering::Acquire) != generation {
			close(&mut message);
		}
		publish(&status, generation, result);
		wake();
	}
	close(&mut message);
	close(&mut call);
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn poll_response(handle: &mut Option<NotificationHandle>) -> bool {
	let Some(handle) = handle else { return false };
	if let Some(response) = &mut handle.response
		&& response
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
			.is_ready()
	{
		handle.response = None;
	}
	handle.response.is_some()
}

fn publish(status: &AtomicU64, generation: u64, outcome: Status) {
	// An OS result must not overwrite the next session/dismissal's state.
	let _ = status.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
		(current >> 8 == generation).then_some(encoded(generation, outcome))
	});
}

fn authorize() -> Status {
	#[cfg(target_os = "macos")]
	{
		if notify_rust::check_bundle().is_err() {
			return Status::Unavailable;
		}
		request_badge_authorization();
		match notify_rust::request_auth_blocking() {
			Ok(true) => {
				macos::install();
				Status::Ready
			}
			Ok(false) => Status::Denied,
			Err(_) => Status::Unavailable,
		}
	}
	#[cfg(target_os = "windows")]
	{
		use windows::{UI::Notifications::ToastNotificationManager, core::HSTRING};
		let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
			windows_toast::APP_ID,
		));
		match notifier {
			Ok(notifier) => windows_setting_status(notifier.Setting(), windows_shortcut_exists()),
			Err(_) => Status::Unavailable,
		}
	}
	#[cfg(not(any(target_os = "macos", target_os = "windows")))]
	{
		Status::Ready
	}
}

/// mac-usernotifications 0.3.1 requests only alerts and sounds, which leaves the Dock unread
/// badge without a Notifications setting. Asking for all three first keeps a single prompt;
/// the crate's request afterwards installs its delegate and reports the decided status.
#[cfg(target_os = "macos")]
fn request_badge_authorization() {
	use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};
	let (send, decided) = std::sync::mpsc::sync_channel(1);
	UNUserNotificationCenter::currentNotificationCenter()
		.requestAuthorizationWithOptions_completionHandler(
			UNAuthorizationOptions::Alert
				| UNAuthorizationOptions::Sound
				| UNAuthorizationOptions::Badge,
			&block2::RcBlock::new(
				move |_: objc2::runtime::Bool, _: *mut objc2_foundation::NSError| {
					let _ = send.try_send(());
				},
			),
		);
	let _ = decided.recv();
}

#[cfg(target_os = "windows")]
fn windows_setting_status(
	setting: windows::core::Result<windows::UI::Notifications::NotificationSetting>,
	has_shortcut: bool,
) -> Status {
	use windows::{UI::Notifications::NotificationSetting, core::HRESULT};
	match setting {
		Ok(NotificationSetting::Enabled) => Status::Ready,
		Ok(_) => Status::Denied,
		// Windows may not have a settings entry for an unpackaged desktop app yet.
		// Its notifier can still submit a toast; show() reports delivery errors.
		Err(error) if has_shortcut && error.code() == HRESULT(0x80070490_u32 as i32) => {
			Status::Ready
		}
		Err(_) => Status::Unavailable,
	}
}

#[cfg(target_os = "windows")]
fn windows_shortcut_exists() -> bool {
	std::env::var_os("APPDATA").is_some_and(|root| {
		std::path::PathBuf::from(root)
			.join("Microsoft/Windows/Start Menu/Programs/Wiredusk.lnk")
			.is_file()
	})
}

#[cfg(target_os = "macos")]
use macos::show;
#[cfg(target_os = "windows")]
use windows_toast::show;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn show(alert: &Alert, activation: Activation) -> Result<NotificationHandle, ()> {
	let handle = Arc::new(notification(alert).show().map_err(|_| ())?);
	let response_handle = Arc::clone(&handle);
	Ok(NotificationHandle {
		response: Some(Box::pin(async move {
			response_handle
				.wait_for_action_async(|response| match response {
					notify_rust::NotificationResponse::Default => activation.clicked(None),
					notify_rust::NotificationResponse::Action(action) => {
						activation.clicked(Some(action))
					}
					_ => {}
				})
				.await;
		})),
		close: Box::new(move || {
			if let Ok(handle) = Arc::try_unwrap(handle) {
				handle.close();
			}
		}),
	})
}

#[cfg(any(not(target_os = "windows"), test))]
fn notification(alert: &Alert) -> notify_rust::Notification {
	let mut notification = notify_rust::Notification::new();
	notification
		.appname("Wiredusk")
		.summary(&alert.title)
		.body(&alert.body)
		.timeout(5_000);
	#[cfg(not(any(target_os = "macos", target_os = "windows")))]
	if let Some([answer, decline]) = &alert.buttons {
		notification
			.timeout(120_000)
			.action("default", "Open channel")
			.action(ANSWER, answer)
			.action(DECLINE, decline);
	} else {
		notification.action("default", "Open channel");
	}
	if let Some(path) = &alert.image_path
		&& std::path::Path::new(path.as_ref()).is_file()
	{
		notification.image_path(path);
	}
	// Sound is played independently by the bounded local audio worker.
	#[cfg(target_os = "linux")]
	notification
		.hint(notify_rust::Hint::DesktopEntry(
			"cz.viceverse.serein".into(),
		))
		.hint(notify_rust::Hint::SuppressSound(true));
	notification
}

fn close(outstanding: &mut Option<NotificationHandle>) {
	if let Some(handle) = outstanding.take() {
		#[cfg(not(any(target_os = "macos", target_os = "windows")))]
		drop(handle.response);
		(handle.close)();
	}
}

/// Synthetic handoff check: never sends an OS notification or starts a worker.
#[cfg(debug_assertions)]
pub fn debug_activation_check(channel: model::Id) -> model::Id {
	let mut notifications = Notifications::new(|| {}, || {});
	notifications.generation.store(1, Ordering::Release);
	let click = Activation {
		send: notifications.activation_send.clone(),
		generation: 1,
		channel: Some(channel),
		call: None,
		wake: Arc::clone(&notifications.wake),
		restore: Arc::clone(&notifications.restore),
	};
	click.clicked(None);
	assert_eq!(
		notifications.take_activation(),
		Some(Action::Channel(channel))
	);
	click.clicked(None);
	notifications.dismiss();
	assert_eq!(notifications.take_activation(), None);
	click.clicked(None);
	notifications.clear();
	assert_eq!(notifications.take_activation(), None);
	channel
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn call_actions_only_apply_to_the_current_ring() {
		let notifications = Notifications::new(|| {}, || {});
		notifications.generation.store(1, Ordering::Release);
		let target = CallTarget {
			session: 7,
			channel: model::Id(2),
			attempt: 1,
		};
		let next = CallTarget {
			attempt: 2,
			..target
		};
		let notice = |_| CallNotice {
			title: "Incoming call".into(),
			conversation: "👋".repeat(BODY_BYTES),
			answer: "Answer".into(),
			decline: "Decline".into(),
		};
		let click = |call| Activation {
			send: notifications.activation_send.clone(),
			generation: 1,
			channel: None,
			call: Some(call),
			wake: Arc::clone(&notifications.wake),
			restore: Arc::clone(&notifications.restore),
		};
		notifications.set_incoming_call(Some(target), notice);
		click(target).clicked(Some(ANSWER));
		notifications.set_incoming_call(Some(next), notice);
		assert_eq!(notifications.take_activation(), None);
		assert!(
			notifications
				.incoming
				.lock()
				.unwrap()
				.as_ref()
				.unwrap()
				.1
				.body
				.len()
				<= BODY_BYTES
		);

		click(next).clicked(Some("dismiss"));
		click(next).clicked(Some(DECLINE));
		assert_eq!(
			notifications.take_activation(),
			Some(Action::Call(next, CallAction::Decline))
		);
		click(next).clicked(None);
		notifications.clear_incoming_call();
		assert_eq!(notifications.take_activation(), None);
	}
	#[cfg(target_os = "linux")]
	#[test]
	fn linux_alert_identity_matches_packaged_launcher() {
		let desktop = include_str!("../../../packaging/linux/serein.desktop");
		let app_id = desktop
			.lines()
			.find_map(|line| line.strip_prefix("StartupWMClass="))
			.expect("packaged launcher has an application ID");
		let alert = notification(&Alert {
			title: "Notification test".into(),
			body: GENERIC_BODY.into(),
			image_path: None,
		});
		assert!(
			alert
				.hints
				.contains(&notify_rust::Hint::DesktopEntry(app_id.into()))
		);
		assert!(
			desktop
				.lines()
				.any(|line| line == "X-GNOME-UsesNotifications=true")
		);
	}
	#[cfg(target_os = "windows")]
	#[test]
	fn missing_windows_settings_entry_allows_delivery_but_denials_do_not() {
		use windows::{
			UI::Notifications::NotificationSetting,
			core::{Error, HRESULT},
		};
		assert_eq!(
			windows_setting_status(
				Err(Error::from_hresult(HRESULT(0x80070490_u32 as i32))),
				true
			),
			Status::Ready
		);
		assert_eq!(
			windows_setting_status(
				Err(Error::from_hresult(HRESULT(0x80070490_u32 as i32))),
				false
			),
			Status::Unavailable
		);
		assert_eq!(
			windows_setting_status(Ok(NotificationSetting::DisabledForUser), true),
			Status::Denied
		);
		assert_eq!(
			windows_setting_status(
				Err(Error::from_hresult(HRESULT(0x80004005_u32 as i32))),
				true
			),
			Status::Unavailable
		);
	}

	#[test]
	fn disabled_is_lazy_and_fixed_queue_is_bounded_and_invalidated() {
		let alert = notification(&Alert {
			title: "Wiredusk".into(),
			body: GENERIC_BODY.into(),
			image_path: None,
			buttons: None,
		});
		assert_eq!(alert.summary, "Wiredusk");
		assert_eq!(alert.body, "You have a new message.");
		let mut notifications = Notifications::new(|| {}, || {});
		assert_eq!(notifications.status(), Status::Disabled);
		assert!(notifications.send.is_none());
		assert!(!notifications.notify());
		// Substitute only the queue; tests never authorize or contact an OS notification service.
		let (send, receive) = mpsc::sync_channel(QUEUE_ITEMS);
		notifications.send = Some(send);
		notifications.generation.store(1, Ordering::Release);
		notifications
			.status
			.store(encoded(1, Status::Ready), Ordering::Release);
		for _ in 0..QUEUE_ITEMS {
			assert!(notifications.notify());
		}
		assert!(!notifications.notify());
		assert_eq!(notifications.status(), Status::QueueFull);
		notifications.dismiss();
		assert_eq!(notifications.status(), Status::Ready);
		for command in receive.try_iter().filter(|command| command.alert.is_some()) {
			assert_ne!(
				command.generation,
				notifications.generation.load(Ordering::Acquire)
			);
		}
		assert!(notifications.notify());
		notifications.clear();
		assert_eq!(notifications.status(), Status::Disabled);
		assert!(!notifications.notify());
		for command in receive.try_iter().filter(|command| command.alert.is_some()) {
			assert_ne!(
				command.generation,
				notifications.generation.load(Ordering::Acquire)
			);
		}
		assert!(
			(std::mem::size_of::<Command>() + TITLE_BYTES + BODY_BYTES + IMAGE_PATH_BYTES)
				* QUEUE_ITEMS
				<= 16 * 1024
		);
		let active_status = notifications.status.load(Ordering::Acquire);
		publish(&notifications.status, 1, Status::Unavailable);
		assert_eq!(notifications.status.load(Ordering::Acquire), active_status);
		assert_eq!(notifications.status(), Status::Disabled);

		{
			let mut notifications = Notifications::new(|| {}, || {});
			let (send, receive) = mpsc::sync_channel(QUEUE_ITEMS);
			notifications.send = Some(send);
			notifications.generation.store(1, Ordering::Release);
			notifications
				.status
				.store(encoded(1, Status::Ready), Ordering::Release);
			assert!(notifications.notify_message("A sender".into(), "Hello there".into(), None));
			let alert = receive.try_recv().unwrap().alert.unwrap();
			assert_eq!((&*alert.title, &*alert.body), ("A sender", "Hello there"));
			assert!(!notifications.notify_message(
				"x".repeat(TITLE_BYTES + 1),
				"Message".into(),
				None
			));
			assert!(receive.try_recv().is_err());
		}
	}
}
