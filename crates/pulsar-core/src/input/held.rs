//! What a client holds down on the host: keys, mouse buttons and non-neutral pads, seen from the events it sends.
//!
//! A client that stops sending input mid-session ("Only watch", Settings → Security / the session menu) would leave
//! whatever was down at that moment pressed on the host, because the matching up never goes out. Feed every sent
//! event to [`HeldInput::observe`]; when sending stops, send [`HeldInput::release`]'s events first.
//!
//! Input events are single datagrams: a lost key-up (a Wi-Fi stall, a full queue) left the key down on the host until
//! it was pressed again — a "stuck" Ctrl / Alt. So the client also sends [`HeldInput::snapshot`] a few times a second
//! (`Msg::InputHeld`), and the host's [`HostHeld`] lets go of whatever it holds that the snapshot no longer lists.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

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
	/// When a key or mouse button last went down or up.
	kb_changed: Option<Instant>,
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
				self.kb_changed = Some(Instant::now());
				if *down {
					self.keys.insert(*code);
				} else {
					self.keys.remove(code);
				}
			}
			InputEvent::PointerButton { button, down } => {
				self.kb_changed = Some(Instant::now());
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

	/// The keys and mouse buttons down right now, for `Msg::InputHeld`.
	pub fn snapshot(&self) -> (Vec<u32>, Vec<u8>) {
		(self.keys.iter().copied().collect(), self.buttons.iter().copied().collect())
	}

	/// Whether a snapshot is worth sending: something is down, or a key / button changed within `linger` (an empty
	/// snapshot then still reaches the host to release a key whose up was lost). An idle session sends none.
	pub fn snapshot_due(&self, linger: Duration) -> bool {
		!self.keys.is_empty() || !self.buttons.is_empty() || self.kb_changed.is_some_and(|t| t.elapsed() < linger)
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

/// How long a key / button must have been down on the host before a snapshot that leaves it out may release it. A
/// snapshot sent just BEFORE a press can arrive just after it (a path switch, a reorder); every snapshot the client
/// sends after the press lists it, so a real lost up is still caught on a later one.
pub const HOST_RELEASE_GUARD: Duration = Duration::from_millis(400);

/// Host side: the keys and mouse buttons a session's input holds down, and since when (the first down; a key repeat
/// doesn't move it). Feed every event the session injects to [`HostHeld::observe`]; on a client snapshot, inject
/// [`HostHeld::stale`]'s ups.
#[derive(Debug, Default)]
pub struct HostHeld {
	keys: BTreeMap<u32, Instant>,
	buttons: BTreeMap<u8, Instant>,
}

impl HostHeld {
	pub fn new() -> Self {
		Self::default()
	}

	/// Note an event that was handed to the injector at `now`.
	pub fn observe(&mut self, ev: &InputEvent, now: Instant) {
		match *ev {
			InputEvent::Key { code, down: true } => {
				self.keys.entry(code).or_insert(now);
			}
			InputEvent::Key { code, down: false } => {
				self.keys.remove(&code);
			}
			InputEvent::PointerButton { button, down: true } => {
				self.buttons.entry(button).or_insert(now);
			}
			InputEvent::PointerButton { button, down: false } => {
				self.buttons.remove(&button);
			}
			_ => {}
		}
	}

	/// The ups for what is held here but not in the client's snapshot (and has been down for at least
	/// [`HOST_RELEASE_GUARD`]); they are forgotten here as they are returned.
	pub fn stale(&mut self, keys: &[u32], buttons: &[u8], now: Instant) -> Vec<InputEvent> {
		let old = |t: &Instant| now.saturating_duration_since(*t) >= HOST_RELEASE_GUARD;
		let k: Vec<u32> = self.keys.iter().filter(|(c, t)| !keys.contains(c) && old(t)).map(|(c, _)| *c).collect();
		let b: Vec<u8> = self.buttons.iter().filter(|(c, t)| !buttons.contains(c) && old(t)).map(|(c, _)| *c).collect();
		let mut out = Vec::with_capacity(k.len() + b.len());
		for code in k {
			self.keys.remove(&code);
			out.push(InputEvent::Key { code, down: false });
		}
		for button in b {
			self.buttons.remove(&button);
			out.push(InputEvent::PointerButton { button, down: false });
		}
		out
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn snapshot_lists_what_is_down() {
		let mut h = HeldInput::new();
		h.observe(&InputEvent::Key { code: 29, down: true });
		h.observe(&InputEvent::Key { code: 56, down: true });
		h.observe(&InputEvent::Key { code: 56, down: false });
		h.observe(&InputEvent::PointerButton { button: 0, down: true });
		assert_eq!(h.snapshot(), (vec![29], vec![0]));
		assert!(h.snapshot_due(Duration::ZERO));
		h.observe(&InputEvent::Key { code: 29, down: false });
		h.observe(&InputEvent::PointerButton { button: 0, down: false });
		// Nothing down: due only while the last change is recent.
		assert!(h.snapshot_due(Duration::from_secs(3)));
		assert!(!h.snapshot_due(Duration::ZERO));
		assert!(!HeldInput::new().snapshot_due(Duration::from_secs(3)));
	}

	#[test]
	fn host_releases_a_key_whose_up_was_lost() {
		let t0 = Instant::now();
		let mut h = HostHeld::new();
		h.observe(&InputEvent::Key { code: 29, down: true }, t0); // Ctrl; its up never arrives
		h.observe(&InputEvent::Key { code: 42, down: true }, t0); // Shift, still held
		h.observe(&InputEvent::PointerButton { button: 0, down: true }, t0);
		let later = t0 + HOST_RELEASE_GUARD;
		assert_eq!(
			h.stale(&[42], &[], later),
			vec![InputEvent::Key { code: 29, down: false }, InputEvent::PointerButton { button: 0, down: false }]
		);
		// Released once: the next snapshot finds nothing more to do.
		assert!(h.stale(&[42], &[], later).is_empty());
		assert!(h.stale(&[], &[], later).contains(&InputEvent::Key { code: 42, down: false }));
	}

	#[test]
	fn host_keeps_a_fresh_press_an_older_snapshot_does_not_list() {
		let t0 = Instant::now();
		let mut h = HostHeld::new();
		h.observe(&InputEvent::Key { code: 30, down: true }, t0);
		// A snapshot sent before the press, arriving right after it.
		assert!(h.stale(&[], &[], t0 + Duration::from_millis(20)).is_empty());
		// A key repeat doesn't restart the guard.
		h.observe(&InputEvent::Key { code: 30, down: true }, t0 + Duration::from_millis(300));
		assert_eq!(h.stale(&[], &[], t0 + HOST_RELEASE_GUARD), vec![InputEvent::Key { code: 30, down: false }]);
	}

	#[test]
	fn host_forgets_what_was_released_normally() {
		let t0 = Instant::now();
		let mut h = HostHeld::new();
		h.observe(&InputEvent::Key { code: 30, down: true }, t0);
		h.observe(&InputEvent::Key { code: 30, down: false }, t0);
		assert!(h.stale(&[], &[], t0 + Duration::from_secs(5)).is_empty());
	}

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
