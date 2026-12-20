//! Per-controller vibration strength on the client: level 0 = off, 1 = weak, 2 = medium (the
//! default), 3 = strong (full). The host's 8-bit motor magnitude is scaled by `level / 3`, so
//! "off" stops the motors outright and "strong" passes them through.

/// The level a pad without a setting uses (medium).
pub const DEFAULT_LEVEL: u8 = 2;

/// The host's 8-bit magnitude `v` as a 16-bit motor magnitude (SDL's range) at `level`
/// (0..=3; higher levels act as 3).
pub fn scale_u16(v: u8, level: u8) -> u16 {
	let lvl = level.min(3) as u32;
	(((v as u32) << 8) * lvl / 3) as u16
}

/// A level as a token ("off" / "weak" / "medium" / "strong"); anything unknown reads as
/// medium.
pub fn token(level: u8) -> &'static str {
	match level {
		0 => "off",
		1 => "weak",
		3 => "strong",
		_ => "medium",
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn levels_scale_by_thirds() {
		assert_eq!(scale_u16(255, 0), 0);
		assert_eq!(scale_u16(255, 1), 0xFF00 / 3);
		assert_eq!(scale_u16(255, 2), (0xFF00u32 * 2 / 3) as u16);
		assert_eq!(scale_u16(255, 3), 0xFF00);
		assert_eq!(token(0), "off");
		assert_eq!(token(DEFAULT_LEVEL), "medium");
		assert_eq!(token(9), "medium");
	}
}
