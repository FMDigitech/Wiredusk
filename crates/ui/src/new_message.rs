//! One bounded friend picker for starting a conversation, adding to an existing group, or
//! turning a direct message into a group with its recipient.
use crate::{avatars::Avatars, design, dialog};
use client_core::{Command, State, user_actions::MAX_GROUP_RECIPIENTS, voice::Phase};
use model::Id;

/// Friends listed at once; searching narrows the rest.
const FRIENDS: usize = 16;

#[derive(Default)]
pub(crate) struct NewMessageUi {
	open: bool,
	generation: u64,
	group: Option<Id>,
	/// A direct message `(channel, recipient)` growing into a group: its recipient stays chosen.
	dm: Option<(Id, Id)>,
	submitted: Option<u64>,
	error: Option<&'static str>,
	queried_recipients: Vec<Id>,
	query: String,
	selected: Vec<Id>,
	focus: bool,
	/// Friends for `queried`: the query, the friend view it was built for, and when.
	queried: Option<(String, u64, f64)>,
	matches: Vec<Id>,
}

/// A private call that moves into the group created from its direct message once that group
/// is on screen: the call `(channel, request)` and the group's recipients.
pub(crate) struct GroupCall {
	pub from: (Id, u64),
	pub people: Vec<Id>,
}

/// The joined, live call of `channel`, as `(channel, request)`.
fn live_call(state: &State, channel: Id) -> Option<(Id, u64)> {
	state
		.voice
		.active
		.as_ref()
		.filter(|call| {
			call.channel == channel && matches!(call.phase, Phase::Connected | Phase::Waiting)
		})
		.map(|call| (call.channel, call.request))
}

/// The recipient of a one-to-one direct message when they are a friend who may join a group.
pub(crate) fn dm_friend(state: &State, channel: Id) -> Option<Id> {
	let channel = state.channel(channel)?;
	let [peer] = channel.recipients.as_slice() else {
		return None;
	};
	(channel.guild.is_none()
		&& channel.kind == 1
		&& !peer.webhook
		&& state.friend(peer.id).is_some())
	.then_some(peer.id)
}

/// The friends matching `query` by display name or handle, alphabetical and bounded.
fn matching_friends(state: &State, query: &str, group: Option<Id>) -> Vec<Id> {
	let query = query.to_lowercase();
	let words: Vec<&str> = query.split_whitespace().collect();
	let mut found: Vec<(String, Id)> = Vec::new();
	for friend in state.friends() {
		if group.is_some_and(|channel| !state.group_recipient_eligible(channel, friend.id)) {
			continue;
		}
		let name = state.user_display_name(friend).to_lowercase();
		let handle = state
			.friend_username(friend.id)
			.unwrap_or_default()
			.to_lowercase();
		if words
			.iter()
			.all(|word| name.contains(word) || handle.contains(word))
		{
			found.push((name, friend.id));
		}
	}
	found.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.0.cmp(&right.1.0)));
	found.truncate(FRIENDS);
	found.into_iter().map(|(_, id)| id).collect()
}

impl NewMessageUi {
	/// Opens the picker for the signed-in session; a stale dialog is dropped on account change.
	pub fn open(&mut self, state: &State) {
		if state.user.is_none() && !state.demo {
			return;
		}
		*self = Self {
			open: true,
			generation: state.generation,
			focus: true,
			..Self::default()
		};
	}
	pub fn open_for_group(&mut self, state: &State, channel: Id) {
		self.open(state);
		self.group = Some(channel);
	}
	/// Opens the picker to make a group of a direct message's recipient and more friends.
	pub fn open_for_dm(&mut self, state: &State, channel: Id) {
		let Some(peer) = dm_friend(state, channel) else {
			return;
		};
		self.open(state);
		self.dm = Some((channel, peer));
		self.selected = vec![peer];
	}

	pub fn show(
		&mut self,
		ctx: &egui::Context,
		state: &mut State,
		avatars: &mut Avatars,
		commands: &mut Vec<Command>,
	) -> Option<GroupCall> {
		if !self.open {
			return None;
		}
		if self.generation != state.generation
			|| self.group.is_some_and(|channel| {
				state.selected != Some(channel) || !state.is_group_dm(channel)
			})
			|| self.dm.is_some_and(|(channel, peer)| {
				state.selected != Some(channel) || dm_friend(state, channel) != Some(peer)
			}) {
			*self = Self::default();
			return None;
		}
		let group = self.group;
		let dm = self.dm;
		if let Some(channel) = group
			&& let Some(request) = self.submitted
			&& let Some(success) = state.group_action_completed(channel, request)
		{
			if success {
				// Added from a call, the new member is rung to join it at once.
				if let (Some((_, request)), [user]) =
					(live_call(state, channel), self.selected.as_slice())
					&& let Some(command) = state.ring_recipient(channel, request, *user, false)
				{
					commands.push(command);
				}
				*self = Self::default();
				return None;
			}
			self.submitted = None;
			self.error = state.group_action_status(channel);
		}
		self.selected.retain(|user| match group {
			Some(channel) => state.group_recipient_eligible(channel, *user),
			None => state.friend(*user).is_some(),
		});
		let mut create = false;
		let mut close = false;
		let pending = if group.is_some() {
			self.submitted.is_some() || state.group_action_pending()
		} else {
			state.user_action_pending()
		};
		let full_group = group
			.is_some_and(|channel| state.group_dm_slots(channel).is_none_or(|slots| slots == 0));
		let title = if group.is_some() || dm.is_some() {
			"group-add-title"
		} else {
			"new-message-title"
		};
		let subtitle = if group.is_some() {
			"group-add-subtitle"
		} else if dm.is_some_and(|(channel, _)| live_call(state, channel).is_some()) {
			"group-create-call-subtitle"
		} else if dm.is_some() {
			"group-create-subtitle"
		} else {
			"new-message-subtitle"
		};
		let response = dialog::Dialog::new("new-message", crate::i18n::translate(title))
			.subtitle(crate::i18n::translate(subtitle))
			.width(440.0)
			.show(ctx, |d| {
				d.content(|ui| {
					let input = design::input(
						ui,
						egui::TextEdit::singleline(&mut self.query)
							.align(egui::Align2::LEFT_CENTER)
							.hint_text(crate::i18n::translate("new-message-search"))
							.char_limit(128),
					);
					if std::mem::take(&mut self.focus) {
						input.request_focus();
					}
					if group.is_none() && dm.is_none() {
						design::hint(ui, &crate::i18n::translate("new-message-hint"));
					}
					if full_group {
						design::hint(ui, &crate::i18n::translate("group-add-full"));
					}
					if let Some(error) = self.error {
						design::hint(ui, error);
					}
					ui.add_space(8.0);
				});
				d.content(|ui| {
					egui::ScrollArea::vertical()
						.id_salt("new-message-people")
						.max_height((ctx.content_rect().height() - 340.0).clamp(80.0, 300.0))
						.auto_shrink([false, true])
						.show(ui, |ui| {
							// Rebuild at most once a second, like the other search lists.
							let now = ui.input(|input| input.time);
							let view = state.relationship_view();
							let stale = self.queried.as_ref().is_none_or(|(query, cached, at)| {
								*query != self.query
									|| *cached != view
									|| !(0.0..1.0).contains(&(now - at))
							});
							let roster = group
								.and_then(|channel| state.channel(channel))
								.map_or(&[][..], |channel| channel.recipients.as_slice());
							if stale
								|| !roster
									.iter()
									.map(|user| user.id)
									.eq(self.queried_recipients.iter().copied())
							{
								let query = self.query.clone();
								self.matches = matching_friends(state, &query, group);
								self.queried = Some((query, view, now));
								self.queried_recipients =
									roster.iter().map(|user| user.id).collect();
							}
							if self.matches.is_empty() {
								ui.label(crate::i18n::translate("new-message-no-people-found"));
							}
							for index in 0..self.matches.len() {
								let id = self.matches[index];
								let Some(friend) = state.friend(id) else {
									continue;
								};
								let selected = self.selected.contains(&id);
								let full = self.selected.len() >= MAX_GROUP_RECIPIENTS;
								// The direct message's own recipient is always in its group.
								let locked = dm.is_some_and(|(_, peer)| peer == id);
								let enabled =
									!pending && !full_group && !locked && (selected || !full);
								let handle = state.friend_username(id).unwrap_or_default();
								let response = ui
									.push_id(id.0, |ui| {
										ui.add_enabled_ui(enabled, |ui| {
											design::selection_row(
												ui,
												selected,
												state.user_display_name(friend),
												&format!("@{handle}"),
												|ui, rect| {
													avatars.paint_user(
														ui, friend, 32.0, rect, state.demo,
													);
												},
											)
										})
										.inner
									})
									.inner;
								if response.clicked() {
									if selected {
										self.selected.retain(|user| *user != id);
									} else {
										if group.is_some() {
											self.selected.clear();
										}
										self.selected.push(id);
									}
								}
							}
						});
				});
				d.footer(|ui| {
					let ready = self.selected.len() >= if dm.is_some() { 2 } else { 1 }
						&& !full_group
						&& !pending
						&& (state.demo || state.gateway_connected);
					let action = if group.is_some() {
						"group-add-confirm"
					} else if dm.is_some() {
						"group-create-confirm"
					} else {
						"new-message-create"
					};
					create = ui
						.add_enabled_ui(ready, |ui| {
							dialog::action(ui, action, dialog::Action::Primary)
						})
						.inner
						.clicked();
					close = ui
						.add_enabled_ui(self.submitted.is_none(), |ui| {
							dialog::action(ui, "new-message-cancel", dialog::Action::Neutral)
						})
						.inner
						.clicked();
				});
			});
		let mut moved = None;
		if create {
			// Grown from a call, the group takes the call over once it is on screen.
			if let Some((channel, _)) = dm
				&& let Some(from) = live_call(state, channel)
			{
				let mut people = self.selected.clone();
				people.sort_unstable_by_key(|user| user.0);
				moved = Some(GroupCall { from, people });
			}
			if let Some(command) = self.issue(state) {
				if let Command::GroupAction { request, .. } = &command {
					self.submitted = Some(*request);
					self.error = None;
				} else {
					close = true;
				}
				commands.push(command);
			} else if group.is_none() && self.opened(state) {
				// The conversation was already loaded, or already on screen.
				close = true;
			} else {
				moved = None;
			}
		}
		if (close || response.close) && self.submitted.is_none() {
			*self = Self::default();
		}
		moved
	}
	/// One recipient opens a DM; more become a group the service admits.
	fn issue(&self, state: &mut State) -> Option<Command> {
		if let Some(channel) = self.group {
			let [user] = self.selected.as_slice() else {
				return None;
			};
			return state.add_group_recipient(channel, *user);
		}
		if let [user] = self.selected.as_slice() {
			let friend = state.friend(*user)?.clone();
			return state.open_user_dm(&friend);
		}
		state.create_group_dm(&self.selected)
	}
	/// Whether the selected conversation is the one these people would start.
	fn opened(&self, state: &State) -> bool {
		let kind = if self.selected.len() == 1 { 1 } else { 3 };
		state
			.selected
			.and_then(|id| state.channel(id))
			.is_some_and(|channel| {
				channel.guild.is_none()
					&& channel.kind == kind
					&& channel.recipients.len() == self.selected.len()
					&& self
						.selected
						.iter()
						.all(|user| channel.recipients.iter().any(|entry| entry.id == *user))
			})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use client_core::{Envelope, Event, user_actions};

	fn fixture() -> (State, Vec<model::User>) {
		let mut state = State {
			demo: true,
			user: Some(model::User {
				id: Id(1),
				name: "Signed in".into(),
				avatar: None,
				webhook: false,
				kind: Default::default(),
				discriminator: 0,
				username: None,
				primary_guild: None,
				cosmetics: None,
			}),
			..Default::default()
		};
		let people: Vec<model::User> = (0..2)
			.map(|index| model::User {
				id: Id(20 + index),
				name: format!("Friend {index}"),
				avatar: None,
				webhook: false,
				kind: Default::default(),
				discriminator: 0,
				username: None,
				primary_guild: None,
				cosmetics: None,
			})
			.collect();
		for event in [
			user_actions::Event::Relationships(Some(vec![])),
			user_actions::Event::Friends(Some(
				people
					.iter()
					.map(|user| (user.clone(), "synthetic.handle".into()))
					.collect(),
			)),
		] {
			state.apply(Envelope {
				generation: state.generation,
				event: Event::UserAction(event),
			});
		}
		(state, people)
	}

	#[test]
	fn the_group_picker_filters_current_members_and_targets_the_existing_group() {
		let (mut state, people) = fixture();
		state.channels.push(model::Channel {
			id: Id(50),
			guild: None,
			kind: 3,
			name: "Synthetic group".into(),
			recipients: vec![people[0].clone()],
			parent_id: None,
			position: 0,
			last_message: None,
			member_list_id: None,
			tags: None,
			message_count: None,
			icon: None,
			user_limit: None,
			bitrate: None,
			slowmode: 0,
		});
		state.invalidate_navigation();
		state.selected = Some(Id(50));
		assert_eq!(matching_friends(&state, "", Some(Id(50))), [people[1].id]);
		let mut picker = NewMessageUi::default();
		picker.open_for_group(&state, Id(50));
		picker.selected = vec![people[1].id];
		assert!(matches!(
			picker.issue(&mut state),
			Some(Command::GroupAction {
				action: client_core::group_actions::Action::AddRecipient { channel: Id(50), user },
				..
			}) if user == people[1].id
		));
	}

	#[test]
	fn the_picker_opens_a_friend_and_creates_a_group_from_the_selected_people() {
		let (mut state, people) = fixture();
		let mut picker = NewMessageUi::default();
		picker.open(&state);
		assert!(picker.open && picker.generation == state.generation);
		assert!(picker.issue(&mut state).is_none(), "nothing was chosen");
		picker.selected = vec![people[0].id];
		assert!(matches!(
			picker.issue(&mut state),
			Some(Command::UserAction {
				action: user_actions::Action::OpenDm(user),
				..
			}) if user == people[0].id
		));
		// A second picker run creates the group instead of replacing the DM request.
		let (mut state, people) = fixture();
		let mut picker = NewMessageUi::default();
		picker.open(&state);
		picker.selected = people.iter().map(|user| user.id).collect();
		let Some(Command::UserAction {
			action: user_actions::Action::CreateGroup { recipients },
			..
		}) = picker.issue(&mut state)
		else {
			panic!("expected one group request");
		};
		assert_eq!(
			recipients,
			people.iter().map(|user| user.id).collect::<Vec<_>>()
		);
		// Regression: choosing the group already on screen sends nothing but still closes.
		state.channels.push(model::Channel {
			user_limit: None,
			bitrate: None,
			slowmode: 0,
			last_message: None,
			id: Id(50),
			guild: None,
			parent_id: None,
			position: 0,
			name: "Synthetic group".into(),
			kind: 3,
			recipients: people.clone(),
			member_list_id: None,
			tags: None,
			message_count: None,
			icon: None,
		});
		state.invalidate_navigation();
		state.selected = Some(Id(50));
		assert!(picker.issue(&mut state).is_none() && picker.opened(&state));
		picker.selected.truncate(1);
		assert!(!picker.opened(&state), "one person is not this group");
	}
}
