use super::{Activation, Alert, NotificationHandle};
use windows::{
	Data::Xml::Dom::{XmlDocument, XmlElement},
	Foundation::{DateTime, IReference, PropertyValue, TypedEventHandler},
	UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager},
	core::{HSTRING, IInspectable, Interface},
};

pub(super) const APP_ID: &str = "cz.viceverse.serein";

pub(super) fn show(alert: &Alert, activation: Activation) -> Result<NotificationHandle, ()> {
	show_toast(alert, activation).map_err(|_| ())
}

fn show_toast(alert: &Alert, activation: Activation) -> windows::core::Result<NotificationHandle> {
	let app = HSTRING::from(APP_ID);
	let group = HSTRING::from("wiredusk");
	let tag = HSTRING::from(if alert.buttons.is_some() {
		"call"
	} else {
		"message"
	});
	let image = alert
		.image_path
		.as_deref()
		.filter(|path| std::path::Path::new(path).is_file())
		.and_then(|path| url::Url::from_file_path(path).ok());
	let (scenario, actions) = if alert.buttons.is_some() {
		(
			r#"scenario="incomingCall""#,
			r#"<actions><action arguments="answer"/><action arguments="decline"/></actions>"#,
		)
	} else {
		("", "")
	};
	let logo = if image.is_some() {
		r#"<image placement="appLogoOverride" hint-crop="circle"/>"#
	} else {
		""
	};
	let xml = XmlDocument::new()?;
	xml.LoadXml(&HSTRING::from(format!(
		r#"<toast {scenario}><visual><binding template="ToastGeneric"><text/><text/>{logo}</binding></visual>{actions}<audio silent="true"/></toast>"#,
	)))?;
	let text = xml.GetElementsByTagName(&HSTRING::from("text"))?;
	text.Item(0)?
		.SetInnerText(&HSTRING::from(alert.title.as_ref()))?;
	text.Item(1)?
		.SetInnerText(&HSTRING::from(alert.body.as_ref()))?;
	if let Some(image) = image {
		xml.GetElementsByTagName(&HSTRING::from("image"))?
			.Item(0)?
			.cast::<XmlElement>()?
			.SetAttribute(&HSTRING::from("src"), &HSTRING::from(image.as_str()))?;
	}
	if let Some([answer, decline]) = &alert.buttons {
		let buttons = xml.GetElementsByTagName(&HSTRING::from("action"))?;
		buttons
			.Item(0)?
			.cast::<XmlElement>()?
			.SetAttribute(&HSTRING::from("content"), &HSTRING::from(answer.as_ref()))?;
		buttons
			.Item(1)?
			.cast::<XmlElement>()?
			.SetAttribute(&HSTRING::from("content"), &HSTRING::from(decline.as_ref()))?;
	}

	let toast = ToastNotification::CreateToastNotification(&xml)?;
	toast.SetTag(&tag)?;
	toast.SetGroup(&group)?;
	// Limit how long a call toast can outlive an unexpected process exit.
	if alert.buttons.is_some()
		&& let Ok(age) = std::time::UNIX_EPOCH.elapsed()
	{
		const SECONDS_FROM_1601_TO_1970: u64 = 11_644_473_600;
		let seconds = age
			.as_secs()
			.saturating_add(SECONDS_FROM_1601_TO_1970)
			.saturating_add(120);
		let ticks = i64::try_from(seconds.saturating_mul(10_000_000)).unwrap_or(i64::MAX);
		let expires = PropertyValue::CreateDateTime(DateTime {
			UniversalTime: ticks,
		})?
		.cast::<IReference<DateTime>>()?;
		toast.SetExpirationTime(&expires)?;
	}
	let notifier = ToastNotificationManager::CreateToastNotifierWithId(&app)?;
	let handler = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
		let args = args
			.as_ref()
			.and_then(|args| args.cast::<ToastActivatedEventArgs>().ok())
			.and_then(|args| args.Arguments().ok())
			.filter(|args| !args.is_empty())
			.map(|args| args.to_string());
		activation.clicked(args.as_deref());
		Ok(())
	});
	let token = toast.Activated(&handler)?;
	notifier.Show(&toast)?;
	Ok(NotificationHandle {
		close: Box::new(move || {
			let _ = toast.RemoveActivated(token);
			let _ = notifier.Hide(&toast);
			let _ = ToastNotificationManager::History()
				.and_then(|history| history.RemoveGroupedTagWithId(&tag, &group, &app));
		}),
	})
}
