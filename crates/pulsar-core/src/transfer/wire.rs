//! What travels: datagram frames (first byte [`TAG_XFER`]) and, inside the reliable pipe they
//! build, records. Design: `docs/agents/file-transfer.md`.

use serde::{Deserialize, Serialize};

pub use crate::service::media::TAG_XFER;

/// Highest protocol version this build speaks.
pub const VERSION: u8 = 1;
/// The largest session payload (tag included): what a parity packet for a full video packet takes,
/// so a frame fits a 1280-byte MTU on every path (see `media::RTP_MAX_PACKET`).
pub const FRAME_MAX: usize = crate::service::media::RTP_MAX_PACKET + 10;
const DATA_HEAD: usize = 18;
/// Stream bytes in one full segment.
pub const SEGMENT: usize = FRAME_MAX - DATA_HEAD;
/// The most segments a receiver ever allows in flight (the acknowledgement bitmap fits a frame).
pub const WINDOW_MAX: u64 = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame<'a> {
	/// "I speak this protocol." `reply`: say the same back. `cap_kbps`: the relay's limit for this
	/// session as the connecting side knows it (0 = none known).
	Hello {
		version: u8,
		reply: bool,
		cap_kbps: u32,
	},
	/// Segment `seq` of a pipe. `ts`: the sender's clock (µs, wrapping), echoed in the ACK.
	Data {
		pipe: u32,
		seq: u64,
		ts: u32,
		data: &'a [u8],
	},
	/// Every segment below `cum` is here, and those set in `bits` (bit 0 = `cum + 1`).
	/// Segments below `limit` may be sent. `ts`: the newest one received, `held_us` ago.
	Ack {
		pipe: u32,
		cum: u64,
		limit: u64,
		ts: u32,
		held_us: u32,
		bits: &'a [u8],
	},
	/// Asks for an [`Frame::Ack`] (a lost window update would block the sender for good).
	Probe {
		pipe: u32,
	},
	/// The pipe is over; repeated until [`Frame::ResetAck`].
	Reset {
		pipe: u32,
		code: u8,
	},
	ResetAck {
		pipe: u32,
	},
	/// Of a session through a relay that drops everything after so many bytes: `total` as this side
	/// was told (0 = not told), and what this side has `sent` to the relay so far.
	Relay {
		total: u64,
		sent: u64,
	},
}

impl Frame<'_> {
	pub fn encode(&self) -> Vec<u8> {
		let mut v = Vec::with_capacity(64);
		v.push(TAG_XFER);
		match *self {
			Frame::Hello {
				version,
				reply,
				cap_kbps,
			} => {
				v.extend_from_slice(&[0, version, reply as u8]);
				v.extend_from_slice(&cap_kbps.to_be_bytes());
			}
			Frame::Data {
				pipe,
				seq,
				ts,
				data,
			} => {
				v.reserve(DATA_HEAD + data.len());
				v.push(1);
				v.extend_from_slice(&pipe.to_be_bytes());
				v.extend_from_slice(&seq.to_be_bytes());
				v.extend_from_slice(&ts.to_be_bytes());
				v.extend_from_slice(data);
			}
			Frame::Ack {
				pipe,
				cum,
				limit,
				ts,
				held_us,
				bits,
			} => {
				v.push(2);
				v.extend_from_slice(&pipe.to_be_bytes());
				v.extend_from_slice(&cum.to_be_bytes());
				v.extend_from_slice(&limit.to_be_bytes());
				v.extend_from_slice(&ts.to_be_bytes());
				v.extend_from_slice(&held_us.to_be_bytes());
				v.extend_from_slice(bits);
			}
			Frame::Probe { pipe } => {
				v.push(3);
				v.extend_from_slice(&pipe.to_be_bytes());
			}
			Frame::Reset { pipe, code } => {
				v.push(4);
				v.extend_from_slice(&pipe.to_be_bytes());
				v.push(code);
			}
			Frame::ResetAck { pipe } => {
				v.push(5);
				v.extend_from_slice(&pipe.to_be_bytes());
			}
			Frame::Relay { total, sent } => {
				v.push(6);
				v.extend_from_slice(&total.to_be_bytes());
				v.extend_from_slice(&sent.to_be_bytes());
			}
		}
		v
	}

	/// `None`: not a frame, or one of a later version (both are ignored).
	pub fn decode(b: &[u8]) -> Option<Frame<'_>> {
		let (&[tag, kind], r) = b.split_first_chunk::<2>()?;
		if tag != TAG_XFER {
			return None;
		}
		let mut r = Bytes(r);
		Some(match kind {
			0 => Frame::Hello {
				version: r.u8()?,
				reply: r.u8()? & 1 != 0,
				cap_kbps: r.u32()?,
			},
			1 => Frame::Data {
				pipe: r.u32()?,
				seq: r.u64()?,
				ts: r.u32()?,
				data: r.0,
			},
			2 => Frame::Ack {
				pipe: r.u32()?,
				cum: r.u64()?,
				limit: r.u64()?,
				ts: r.u32()?,
				held_us: r.u32()?,
				bits: r.0,
			},
			3 => Frame::Probe { pipe: r.u32()? },
			4 => Frame::Reset {
				pipe: r.u32()?,
				code: r.u8()?,
			},
			5 => Frame::ResetAck { pipe: r.u32()? },
			6 => Frame::Relay {
				total: r.u64()?,
				sent: r.u64()?,
			},
			_ => return None,
		})
	}
}

struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
	fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
		let (head, rest) = self.0.split_first_chunk::<N>()?;
		self.0 = rest;
		Some(*head)
	}
	fn u8(&mut self) -> Option<u8> {
		self.take::<1>().map(|b| b[0])
	}
	fn u32(&mut self) -> Option<u32> {
		self.take().map(u32::from_be_bytes)
	}
	fn u64(&mut self) -> Option<u64> {
		self.take().map(u64::from_be_bytes)
	}
}

/// File bytes per [`Record::Data`].
pub const PIECE: usize = 64 * 1024;
/// A checksum follows each block of a file, and a copy goes on from a block border.
pub const BLOCK: u64 = 4 * 1024 * 1024;
/// The reset code of a transfer that waits for an answer. Older versions take it for `Other`.
pub const ASKED: u8 = 250;
/// Larger records are not ours: the peer is broken or hostile.
const RECORD_MAX: usize = PIECE + 1024;

/// One file or folder of a transfer. Paths are relative, `/`-separated, and untrusted.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
	pub path: String,
	#[serde(default)]
	pub dir: bool,
	#[serde(default)]
	pub size: u64,
	/// Last change, milliseconds since 1970 (0 = unknown). -1: unknown, and it may have changed
	/// since it was offered before, so all of it is sent.
	#[serde(default)]
	pub mtime: i64,
	/// May be run (Unix).
	#[serde(default)]
	pub exec: bool,
	/// When the sender's file system last saw a change of any kind, by its clock (ms since 1970,
	/// 0 = unknown). Only told for an update, see [`Control::Accept`].
	#[serde(default, skip_serializing_if = "zero")]
	pub changed: i64,
}

fn zero(n: &i64) -> bool {
	*n == 0
}

/// A file or folder that was not copied, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
	pub path: String,
	pub reason: super::Reason,
	/// In an update: what is wrong with the file that is there. `reason` is `DiskError` then.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub obstacle: Option<super::Obstacle>,
}

impl Problem {
	pub(super) fn new(path: String, reason: super::Reason) -> Self {
		Self {
			path,
			reason,
			obstacle: None,
		}
	}

	/// In English, for a list of what was left out.
	pub fn text(&self) -> &'static str {
		self.obstacle.map_or(self.reason.text(), |o| o.text())
	}
}

/// Records of a pipe, in order. JSON for what is rare and may grow (unknown fields are ignored),
/// bytes for file data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
	/// First record from the side that has the files.
	Offer {
		id: String,
		name: String,
		/// Where to, as the sender asked; the receiver decides.
		#[serde(default)]
		dest: String,
		#[serde(default)]
		folder: bool,
		/// What to do about a folder that is there: `ask`, `update`, else a new copy. Its presence
		/// says that the sender knows the update records.
		#[serde(default)]
		existing: Option<String>,
		/// The folders at the top of the transfer.
		#[serde(default)]
		folders: Vec<String>,
		/// The sender's clock, ms since 1970.
		#[serde(default)]
		now: i64,
	},
	/// First record from the side that wants files: send me `path` as transfer `id`. An empty
	/// path: go on with the unfinished transfer `id` of yours.
	Get { id: String, path: String },
	/// First record of a sender that gave up a transfer earlier: forget what is there of it.
	Drop { id: String },
	/// The receiver takes the offer (a refusal is a [`Frame::Reset`]).
	Accept {
		/// It goes into a folder that exists: tell [`Entry::changed`].
		#[serde(default)]
		update: bool,
	},
	/// Receiver, instead of [`Control::Accept`]: these folders exist, ask. Nothing was written; the
	/// sender ends the pipe with [`ASKED`] and offers again once it knows.
	Exists { folders: Vec<String> },
	/// Counted so far; `done`: that is all.
	Totals { files: u64, bytes: u64, done: bool },
	/// The next entry. Files are numbered from 0 in this order (folders are not).
	Entry(Entry),
	/// Receiver, one per file entry and in their order: send it from byte `from` (a block border).
	/// `tail`: checksum (hex) of the block before that.
	Want {
		from: u64,
		#[serde(default)]
		tail: String,
		/// Update: the file there has this many bytes (0 = there is none, or it does not matter).
		/// Blocks that match it are answered with [`Control::Same`].
		#[serde(default)]
		old: u64,
		/// ... and is of one block with this checksum (hex).
		#[serde(default)]
		sum: String,
		/// ... and cannot be replaced: end it at the first difference.
		#[serde(default)]
		check: Option<super::Obstacle>,
	},
	/// Receiver: it is here already, or cannot be saved (`problem`).
	Skip {
		#[serde(default)]
		problem: Option<super::Reason>,
		#[serde(default)]
		obstacle: Option<super::Obstacle>,
	},
	/// Data of the next wanted file follows, from byte `from`.
	/// `compare` (not 0): blocks are compared first, the receiver sends a [`Control::Sum`] with this
	/// number for each one that its old file has whole.
	Begin {
		from: u64,
		#[serde(default)]
		compare: u32,
	},
	/// Receiver: checksum (hex) of the next block of its old file, "" when it cannot be read.
	Sum { of: u32, sum: String },
	/// The next block is the one the old file has.
	Same {},
	/// The file is through. `ok = false`: discard it (it changed or could not be read).
	/// `differs`: that is so, and the receiver said it cannot replace it.
	End {
		ok: bool,
		#[serde(default)]
		differs: bool,
	},
	/// Sender: this was not copied.
	Problem(Problem),
	/// Sender: nothing follows.
	Finish { links: u64 },
	/// Receiver: what is on its disk.
	Progress { files: u64, bytes: u64 },
	/// Receiver: everything is saved.
	Complete {
		files: u64,
		bytes: u64,
		#[serde(default)]
		problems: Vec<Problem>,
		#[serde(default)]
		problem_count: u64,
	},
}

#[derive(Clone, Debug, PartialEq)]
pub enum Record {
	Control(Control),
	Data(Vec<u8>),
	/// SHA-256 of the current block (complete, or the last of the file).
	Check([u8; 32]),
}

impl Record {
	pub fn encode(&self) -> Vec<u8> {
		let json;
		let (kind, body): (u8, &[u8]) = match self {
			Record::Control(c) => {
				json = serde_json::to_vec(c).expect("transfer records serialize");
				(0, &json)
			}
			Record::Data(d) => (1, d),
			Record::Check(h) => (2, h),
		};
		let mut v = Vec::with_capacity(5 + body.len());
		v.push(kind);
		v.extend_from_slice(&(body.len() as u32).to_be_bytes());
		v.extend_from_slice(body);
		v
	}
}

/// Takes records off the byte stream of a pipe.
#[derive(Default)]
pub struct Records {
	buf: Vec<u8>,
	at: usize,
}

/// The stream is not one of ours.
#[derive(Debug, PartialEq, Eq)]
pub struct Garbage;

impl Records {
	pub fn push(&mut self, bytes: &[u8]) {
		if self.at > 0 && (self.at == self.buf.len() || self.at > 4 * PIECE) {
			self.buf.drain(..self.at);
			self.at = 0;
		}
		self.buf.extend_from_slice(bytes);
	}

	/// The next complete record. A control record of an unknown kind is skipped.
	pub fn next(&mut self) -> Result<Option<Record>, Garbage> {
		loop {
			let b = &self.buf[self.at..];
			let Some((&[kind, l0, l1, l2, l3], rest)) = b.split_first_chunk::<5>() else {
				return Ok(None);
			};
			let len = u32::from_be_bytes([l0, l1, l2, l3]) as usize;
			if len > RECORD_MAX || kind > 2 {
				return Err(Garbage);
			}
			let Some(body) = rest.get(..len) else {
				return Ok(None);
			};
			let rec = match kind {
				0 => match serde_json::from_slice::<serde_json::Value>(body) {
					Ok(v) => serde_json::from_value(v).ok().map(Record::Control),
					Err(_) => return Err(Garbage),
				},
				1 => Some(Record::Data(body.to_vec())),
				_ => Some(Record::Check(body.try_into().map_err(|_| Garbage)?)),
			};
			self.at += 5 + len;
			if rec.is_some() {
				return Ok(rec);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_tag_is_nobody_elses() {
		use crate::service::media as m;
		let others = [
			m::TAG_VIDEO,
			m::TAG_AUDIO,
			m::TAG_FEC,
			m::TAG_FEC_RS,
			m::TAG_PROBE,
			m::TAG_DS5,
			m::TAG_AUDIO_FEC,
			crate::pq::TAG_PQ,
			b'{',
		];
		assert!(!others.contains(&TAG_XFER));
	}

	#[test]
	fn frames_round_trip_and_fit() {
		let data = vec![7u8; SEGMENT];
		for f in [
			Frame::Hello {
				version: 1,
				reply: true,
				cap_kbps: 9,
			},
			Frame::Data {
				pipe: 1,
				seq: u64::MAX,
				ts: 3,
				data: &data,
			},
			Frame::Ack {
				pipe: 1,
				cum: 2,
				limit: 3,
				ts: 4,
				held_us: 5,
				bits: &data[..(WINDOW_MAX / 8) as usize],
			},
			Frame::Probe { pipe: 8 },
			Frame::Reset { pipe: 8, code: 2 },
			Frame::ResetAck { pipe: 8 },
		] {
			let b = f.encode();
			assert!(b.len() <= FRAME_MAX, "{}", b.len());
			assert_eq!(Frame::decode(&b), Some(f));
			// What an old peer makes of it: no media, no message.
			assert!(crate::service::media::parse(&b).is_none());
			assert!(crate::service::decode_data(&b).is_none());
		}
		assert_eq!(Frame::decode(&[TAG_XFER, 1, 0]), None);
		assert_eq!(Frame::decode(&[TAG_XFER, 99, 0, 0, 0, 0]), None);
	}

	#[test]
	fn records_survive_any_split_and_unknown_ones_are_skipped() {
		let recs = [
			Record::Control(Control::Offer {
				id: "a".into(),
				name: "ü".into(),
				dest: String::new(),
				folder: true,
				existing: Some("ask".into()),
				folders: vec!["ü".into()],
				now: 5,
			}),
			Record::Data(vec![1; PIECE]),
			Record::Check([9; 32]),
			Record::Control(Control::Skip {
				problem: Some(crate::transfer::Reason::Unreadable),
				obstacle: None,
			}),
		];
		let mut bytes: Vec<u8> = recs[..2].iter().flat_map(Record::encode).collect();
		let later = br#"{"from_the_future":{"x":1}}"#;
		bytes.push(0);
		bytes.extend_from_slice(&(later.len() as u32).to_be_bytes());
		bytes.extend_from_slice(later);
		bytes.extend(recs[2..].iter().flat_map(Record::encode));
		for step in [1, 3, 1000, bytes.len()] {
			let mut r = Records::default();
			let mut got = Vec::new();
			for part in bytes.chunks(step) {
				r.push(part);
				while let Some(x) = r.next().unwrap() {
					got.push(x);
				}
			}
			assert_eq!(got, recs, "split in {step}");
		}
	}

	/// What versions before the update records send, and what they make of ours.
	#[test]
	fn records_of_the_first_version() {
		let read = |s: &str| serde_json::from_str::<Control>(s).unwrap();
		assert_eq!(
			read(r#"{"offer":{"id":"a","name":"b","dest":"","folder":true}}"#),
			Control::Offer {
				id: "a".into(),
				name: "b".into(),
				dest: String::new(),
				folder: true,
				existing: None,
				folders: vec![],
				now: 0
			}
		);
		assert_eq!(read(r#"{"accept":{}}"#), Control::Accept { update: false });
		assert_eq!(
			read(r#"{"begin":{"from":0}}"#),
			Control::Begin {
				from: 0,
				compare: 0
			}
		);
		assert_eq!(
			read(r#"{"end":{"ok":true}}"#),
			Control::End {
				ok: true,
				differs: false
			}
		);
		assert!(matches!(
			read(r#"{"want":{"from":0,"tail":""}}"#),
			Control::Want {
				old: 0,
				check: None,
				..
			}
		));
		// The same shapes, for the readers of that version, which ignore fields they do not know.
		let is = |c: Control, shape: &str| {
			let v = serde_json::to_value(c).unwrap();
			let (k, body) = v.as_object().unwrap().iter().next().unwrap();
			assert_eq!(k, shape);
			assert!(body.is_object());
		};
		is(Control::Accept { update: true }, "accept");
		is(
			Control::End {
				ok: false,
				differs: true,
			},
			"end",
		);
		assert_eq!(
			super::super::Reason::from_code(ASKED),
			super::super::Reason::Other
		);
	}

	#[test]
	fn an_oversized_or_foreign_record_is_garbage() {
		for b in [
			&[1u8, 0xff, 0, 0, 0][..],
			&[7, 0, 0, 0, 1, 0],
			&[0, 0, 0, 0, 1, b'x'],
			&[2, 0, 0, 0, 1, 0],
		] {
			let mut r = Records::default();
			r.push(b);
			assert_eq!(r.next(), Err(Garbage));
		}
	}
}
