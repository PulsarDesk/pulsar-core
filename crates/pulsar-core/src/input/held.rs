//! What a client holds down on the host: keys, mouse buttons and non-neutral pads, seen from the events it sends.
//!
//! A client that stops sending input mid-session ("Only watch", Settings → Security / the session menu) would leave
//! whatever was down at that moment pressed on the host, because the matching up never goes out. Feed every sent
//! event to [`HeldInput::observe`]; when sending stops, send [`HeldInput::release`]'s events first.

use std::collections::{BTreeMap, BTreeSet};

use crate::input::{EmulationTarget, GamepadKind, GamepadState};
use crate::service::InputEvent;

/// The keys, mouse buttons and pads a client has down on the host.
#[derive(Debug, Default)]
pub struct HeldInput {
	keys: BTreeSet<u32>,
	buttons: BTreeSet<u8>,
	/// The legacy single pad (`InputEvent::Gamepad`) is not neutral.
	legacy_pad: bool,
	/// Per slot, how its last non-neutral state was tagged.
	pads: BTreeMap<u8, (GamepadKind, EmulationTarget)>,
}

impl HeldInput {
	pub fn new() -> Self {
		Self::default()
	}

	/// Note an event that was sent to the host.
	pub fn observe(&mut self, ev: &InputEvent) {
		let neutral = GamepadState::default();
		match ev {
			InputEvent::Key { code, down } => {
				if *down {
					self.keys.insert(*code);
				} else {
					self.keys.remove(code);
				}
			}
			InputEvent::PointerButton { button, down } => {
				if *down {
					self.buttons.insert(*button);
				} else {
					self.buttons.remove(button);
				}
			}
			InputEvent::Gamepad(state) => self.legacy_pad = *state != neutral,
			InputEvent::GamepadSlot { slot, kind, target, state } => {
				if *state != neutral {
					self.pads.insert(*slot, (*kind, *target));
				} else {
					self.pads.remove(slot);
				}
			}
			InputEvent::GamepadDisconnect { slot } => {
				self.pads.remove(slot);
			}
			_ => {}
		}
	}

	/// Whether anything is down.
	pub fn any(&self) -> bool {
		!self.keys.is_empty() || !self.buttons.is_empty() || self.legacy_pad || !self.pads.is_empty()
	}

	/// The events that let go of everything held (key and button ups, neutral pads), and forget it.
	pub fn release(&mut self) -> Vec<InputEvent> {
		let mut out = Vec::new();
		out.extend(std::mem::take(&mut self.keys).into_iter().map(|code| InputEvent::Key { code, down: false }));
		out.extend(
			std::mem::take(&mut self.buttons).into_iter().map(|button| InputEvent::PointerButton { button, down: false }),
		);
		if std::mem::take(&mut self.legacy_pad) {
			out.push(InputEvent::Gamepad(GamepadState::default()));
		}
		out.extend(std::mem::take(&mut self.pads).into_iter().map(|(slot, (kind, target))| {
			InputEvent::GamepadSlot { slot, kind, target, state: GamepadState::default() }
		}));
		out
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn releases_only_what_is_still_down() {
		let mut h = HeldInput::new();
		h.observe(&InputEvent::Key { code: 30, down: true });
		h.observe(&InputEvent::Key { code: 31, down: true });
		h.observe(&InputEvent::Key { code: 31, down: false });
		h.observe(&InputEvent::PointerButton { button: 1, down: true });
		let pressed = GamepadState { buttons: 1, ..Default::default() };
		h.observe(&InputEvent::GamepadSlot {
			slot: 1,
			kind: GamepadKind::Xbox,
			target: EmulationTarget::Auto,
			state: pressed,
		});
		h.observe(&InputEvent::GamepadSlot {
			slot: 2,
			kind: GamepadKind::Xbox,
			target: EmulationTarget::Auto,
			state: pressed,
		});
		h.observe(&InputEvent::GamepadDisconnect { slot: 2 });
		assert!(h.any());
		let out = h.release();
		assert_eq!(
			out,
			vec![
				InputEvent::Key { code: 30, down: false },
				InputEvent::PointerButton { button: 1, down: false },
				InputEvent::GamepadSlot {
					slot: 1,
					kind: GamepadKind::Xbox,
					target: EmulationTarget::Auto,
					state: GamepadState::default(),
				},
			]
		);
		assert!(!h.any());
		assert!(h.release().is_empty());
	}
}
