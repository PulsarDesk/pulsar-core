# File transfer

Part of the pulsar-core agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

Code: `crates/pulsar-core/src/transfer.rs` and `transfer/`. Tests: unit tests next to the code,
`tests/session_e2e/s6_files.rs` over an impaired network.

Goal: copying a game folder (100 GB, tens of thousands of files) to a PC or a PS5 over Wi-Fi
works. Lost pieces are sent again, a dropped connection or a restarted app goes on where it
stopped, and a running stream does not notice.

## Parts

| File | Job |
| --- | --- |
| `pump.rs` | `Transfers` (the app's handle) and one async task per session: sends paced datagrams, routes incoming ones, starts, pauses and resumes transfers |
| `pipe.rs` | one reliable ordered byte stream each way per transfer: segments, acknowledgements, loss detection, receive window. Pure |
| `cc.rs` | how fast the session's copies may send, below the stream. Pure |
| `wire.rs` | datagram frames, and the records inside a pipe |
| `sender.rs`, `receiver.rs` | read and write files, each transfer on its own thread, connected by bounded queues |
| `paths.rs` | what a received path may be and what it is called here |
| `store.rs` | what survives a restart |
| `legacy.rs` | peers from before this protocol |

The app chooses files and target folders, decides who may, and shows `Status`. On a host,
`serve_with` feeds the engine through `DataHandlers::transfers`; a client calls `on_payload` and
`on_legacy` from its read loop.

## Wire

Session payloads whose first byte is `TAG_XFER` (0x0b). At most 1146 bytes, the size of the largest
parity packet, so nothing is fragmented on a 1280-byte MTU. Numbers are big-endian.

| Kind | Fields |
| --- | --- |
| 0 `Hello` | version u8, reply u8, cap_kbps u32 (the relay's limit; only the connecting side is told it) |
| 1 `Data` | pipe u32, seq u64, ts u32 (µs), bytes |
| 2 `Ack` | pipe u32, cum u64, limit u64, ts u32, held_us u32, bitmap from cum + 1 |
| 3 `Probe` | pipe u32: answer with an `Ack` |
| 4 `Reset` | pipe u32, code u8 (0 = complete, else a `Reason`); repeated until `ResetAck` |
| 5 `ResetAck` | pipe u32 |

Unknown kinds are ignored. Inside a pipe there are records (length, kind, body): JSON `Control`,
file data of up to 64 KiB, and a SHA-256 after each 4 MiB block and at the end of each file.

A transfer, sender's records on the left:

```
Offer {id, name, dest, folder}      ->
                                    <-  Accept
Entry {path, dir, size, mtime, exec}->      many ahead (512 files)
                                    <-  Want {from, tail} | Skip      one per file, in order
Begin {from}, data, checks, End {ok}->      the wanted files, in order
Totals, Problem                     ->  <-  Progress
Finish                              ->
                                    <-  Complete
```

To fetch, the receiver opens the pipe with `Get {id, path}`, and the `Offer` comes back on it. An
empty path means "go on with your transfer of this id". `Drop {id}` tells the other side to forget
one that was given up while it did not run. A pipe the peer opens for an id replaces the peer's
older pipe of that id, and an `Offer` replaces our own `Get` that is still waiting: so both sides may
go on at the same moment. The side that serves a fetch may go on with it too.

**Adding to it.** A new optional JSON field needs `#[serde(default)]`. A new record or frame kind
is skipped by older versions. Anything they must understand needs a higher `VERSION`, looked at in
`Hello`.

## Mixed versions

Nothing is announced in capabilities, because a client has no way to announce any. Both sides say
`Hello` when the engine starts, a few times. Old versions drop it: it is neither media nor JSON.

- Any frame of ours means the peer is new.
- No answer for 4 s, while the peer is heard otherwise, means it is old. This is only decided when
  something waits to be sent.
- To an old peer single files go as before: 2048-byte `FileChunk`s, no more than 12 at a time, 8
  MB/s. `Status::confirmed` is `false`, as nobody tells whether they arrived. A folder fails with
  `PeerTooOld`. A fetch sends `FsGet`; a fetch the app marked as a folder fails with `PeerTooOld`.
- A transfer that ran with a new peer is never finished the old way: when that peer comes back with
  an older Pulsar, or answers too late, it waits and says `Hello` again.
- From an old peer `FileBegin` / `FileChunk` / `FileEnd` are written to disk by index. Holes are
  reported as `Incomplete` and the partial file is deleted. An old host's refusal (an empty file of
  one chunk) is `NotFound`.
- A file from an old peer that has no control ends as `Failed(NoControl)`, one report per file. The
  peer hears nothing from the engine, so the app may tell it.
- An old client's `FsList` / `FsGet` still reach `DataHandlers::on_fs`; the app keeps answering
  them the old way.

## Flow control and the stream

- **Bounded memory.** The receiver takes 8192 announced files or 8 MiB of names ahead, and 64 MiB
  from an old peer's messages. It grants 4096 segments (4.6 MB) beyond what its thread has
  written. A sender holds what is in flight, 4 MB of records at most, and one listing per folder
  level. The queue into the engine drops when it is full, which the pipe repairs.
- **Loss** is found by time: a segment sent well before one that arrived is lost. The allowance for
  late packets grows when a "lost" one turns up after all. A silent link is probed every second, so
  a copy goes on about a second after the link is back.
- **Pace.** One controller for all copies of the session. It watches how long its own packets queue
  and stays below 25 ms alone and 8 ms while video or audio flows (seen by counting the session's
  media packets). The stream's own controller reacts to far more, so the stream keeps its rate and
  the copy takes what is left.
- **Loss that means nothing.** Wi-Fi loses packets at random; a policer drops without a queue.
  When loss rises, the pace is cut for a moment: if the loss stays, it is the link's and is ignored
  from then on; if it goes away, the copy caused it.
- **Unrepaired video loss** in the client's reports cuts the copy to 60 % at once.
- **Relayed sessions** stay below the relay's limit minus the stream.
- The crypto replay window is 8192 packets instead of 1024: at a copy's packet rate a video packet
  that is 30 ms late would have been refused as too old.

## Integrity

Every datagram is authenticated by the session. On top, SHA-256 per 4 MiB is computed while
reading and compared before writing goes on, which finds memory and logic errors. Nothing is hashed
up front, and nothing is read twice except the block before a resume point. A mismatch pauses the
transfer with `Corrupt`; the block is sent again on resume.

A file that changes while it is read (size or time) is sent again, three times in all, and then
reported as `Changed`. A torn version never gets a name.

## Going on

Identity: a random 128-bit id made by the side that starts, **and** the peer's static public key.
The receiver's journal is filed under a hash of both, so another device that learned an id finds
nothing. The same sources sent to the same place again, while that is unfinished, go on with it.

In `Config::state_dir` (created for this user only; one folder per role, as a peer can be both host
and client of this device):

- `job-<id>.json`: something this device started, until it is over.
- `in-<key>.log`: one JSON line per saved file and per checked block.

The next session with the peer starts what is left by itself, except what a user paused or what
needs something first (`NoSpace`, `NoControl`, ...): `resume` continues those, and
`Stored::reason` says which it is. A source that is gone for now (an unplugged disk, a share that is
offline) pauses with `Unreadable`, also in the middle of a copy; it is never taken for an empty
folder. Links into `/proc` and `/dev/fd` (a file handle) are not stored, as they mean something else
later. A transfer that is complete needs `accept` again before more comes in under its id. The sender walks the
tree again, and the receiver skips what it has.

After a restart the end of the journal is not trusted, because a power cut can keep the journal
and lose the data. Partial files are flushed every 64 MiB and files from 4 MiB when complete.
Blocks after the last flush are read back and compared; small files of the last 40 s are sent
again and replace themselves. The doubt is noted in the journal, so a second restart does not
forget it. The space check counts only what is still missing.

The receiver offers `from` and the checksum of the block before it. The sender compares that with
its file and starts at 0 when it differs, so a source that changed is never glued to old data.

`sweep` deletes what is older than the app wants (two weeks is a good value), `forget_peer` belongs
to removing a pairing, `stored` and `discard` serve a list without a connection. A `Source` with a
filter is not stored: a lost filter could send what it hid.

## Paths

Names on the wire are relative, `/`-separated UTF-8. A path that is empty, absolute, has an empty,
`.` or `..` part, a NUL, or more than 100 levels ends the transfer: no honest sender makes one.
Everything else becomes one plain local name per level:

- Where the target needs it (Windows, and exFAT or NTFS disks elsewhere, found by trying):
  `<>:"\|?*` and control characters become `_`, device names (`CON`, `COM1.txt`) and trailing dots
  and spaces are changed. A drive letter or backslash is thus only a name.
- Names over 240 bytes are shortened with a checksum, keeping the extension.
- Each folder below the target must be a real folder; a link put there meanwhile is not followed.
- The sender does not copy links and special files, and counts the links (`Status::links`). A
  picked link itself is followed.
- Names that are not UTF-8 are sent readable with a checksum.

**Existing files are never overwritten.** A taken name gets a number: `Game (1)`, `save (1).txt`.
Taken means what the file system says, so `data` next to `Data` becomes `data (1)` on Windows and
both survive. The only file a transfer replaces is one it saved itself, when the source has changed
since. Limit: when the app dies between giving a file its name and noting it, that one file is
saved a second time with a number.

A file appears under its name only when it is complete and checked. Until then it is
`.pulsar-<key>.part` (or `.tmp`) in the target folder. Modification times and, between Unix
systems, the executable bit are kept. `Config::file_mode` gives every file the same permissions
instead (the PS5 needs 0755, and Windows has no bit to send).

A single file the system refuses to take (permissions, a virus scanner) is left out and reported as
`DiskError`; the rest goes on. On Windows a file that is in use for a moment is tried again.

## Access

`Config::allowed` is asked before every burst and every incoming batch. `false` stops all copies in
both directions on both sides with `NoControl`; they do not go on by themselves. On a host it must
combine "this guest has control" with "still paired and connected". `forget_peer` ends what still
runs before it deletes the state. `accept` decides whether and
where an offer goes, and must check `Offer::dest` against the folders the guest may write to.
`resolve` does the same for reading; hidden parts of a tree are a `Source::filter`. By default
everything is refused, so a client is asked for nothing unless its app says so.

At most 16 transfers per peer run on the receiving side, `Config::parallel` (3) on the sending one.
There is no size limit; what does not fit the disk (32 MiB are left free) pauses with `NoSpace`,
as early as the sender's count shows it, and goes on when there is room.

## Measured (2026-12-22, userspace network in WSL, ARM64 laptop shared with other builds)

`cargo test --release --test session_e2e -- --ignored --nocapture measure_files`: host to client,
next to a 3 Mbit/s 60 fps synthetic stream, 10 s with and without the copy.

| Link | Copy (Mbit/s) | Frames without | Frames with | Longest gap without / with (ms) | Audio packets lost |
| --- | --- | --- | --- | --- | --- |
| no limit | 902 (1 GiB file done after 6.8 s) | 600 | 410 in 6.8 s | 37 / 64 | 0 / 0 |
| 100 Mbit/s | 81.7 | 600 | 601 | 21 / 20 | 0 / 0 |
| 100 Mbit/s, 1 % loss | 87.3 | 600 | 600 | 58 / 38 | 0 / 0 |
| 100 Mbit/s, 5 % loss | 80.4 | 569 | 600 | 577 / 91 | 2 / 9 |
| 100 Mbit/s, 10 % loss | 57.7 | 458 | 513 | 1145 / 591 | 27 / 9 |
| 100 Mbit/s, 10 % of packets 8 ms late | 54.4 | 601 | 601 | 26 / 28 | 0 / 0 |
| 30 Mbit/s | 22.7 | 600 | 601 | 30 / 21 | 0 / 0 |

One run per row. The frames missing at 5 and 10 % loss are missing without the copy as well: the test
client freezes until a keyframe. Rows vary by about a quarter between runs; with reordering the copy
reached 30 to 88 Mbit/s.

The first row is the test network's and the machine's limit, not the engine's. Never measured on
real Wi-Fi, between two machines, or on a PS5.
