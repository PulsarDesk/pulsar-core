# File transfer

Part of the pulsar-core agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

Code: `crates/pulsar-core/src/transfer.rs` and `transfer/`. Tests: unit tests next to the code,
`transfer/update_tests.rs`, `resume_tests.rs` and `windows_tests.rs` (sender against receiver,
without a network), `tests/session_e2e/` `s6_files.rs`, `s7_update.rs` and `s8_transfer.rs` over an
impaired network.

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
| `source.rs` | what is sent: a path, or a `Tree` the app lists and reads |
| `sender.rs`, `receiver.rs` | read and write files, each transfer on its own thread, connected by bounded queues |
| `paths.rs` | what a received path may be and what it is called here |
| `existing.rs` | what is in a folder that is updated: the same file or not, its real name, may it be replaced |
| `store.rs` | what survives a restart |
| `legacy.rs` | peers from before this protocol |

The app chooses files and target folders, decides who may, and shows `Status`. On a host,
`serve_with` feeds the engine through `DataHandlers::transfers`; a client calls `on_payload` with
**every** payload (it also looks for `NeedPassword`) and `on_legacy` from its read loop.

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
| 6 `Relay` | total u64 (the relay's data limit as this side was told, 0 = not), sent u64 (bytes to the relay); every second while relayed |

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

In an update `Want` may carry a file to compare with; see [Updating a folder](#updating-a-folder).

To fetch, the receiver opens the pipe with `Get {id, path}`, and the `Offer` comes back on it. An
empty path means "go on with your transfer of this id". `Drop {id}` tells the other side to forget
one that was given up while it did not run. A pipe the peer opens for an id replaces the peer's
older pipe of that id, and an `Offer` replaces our own `Get` that is still waiting: so both sides may
go on at the same moment. The side that serves a fetch may go on with it too:
the target and the choice about a folder that exists stay those of the fetch.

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
  peer gets one line for its file list (`FsEntries`, marked `sentinel`, as the desktop's host always
  answered), at most every 2 s: a file refused for any reason is said like that. The text for "no
  control" is the one the desktop knows and translates; keep it.
- A peer that only ever sends the old way counts as old, too.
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

## The relay's data limit

A relay can drop everything of a session, the picture too, after a number of bytes (the official
one: 20 GB). It says so behind `PeerFound` and `Incoming` (`SessionExt` in pulsar-proto: 8 bytes,
which older clients ignore; `connection/handlers.rs` reads them by hand, so this crate builds with
either version of pulsar-proto). An older relay says nothing, and copies run as before.

- Counted is what the relay counts: whole `RelayData` payloads, media and probes included, of both
  directions (`SessionStamps::relay_sent` / `relay_received`). Each side adds its own count to what
  the other says it sent (frame 6), as lost packets count too.
- At three quarters every copy stops with `RelayLimit`, on both sides, whichever was told. The rest is
  the stream's. Nothing starts in that session any more.
- It never goes on by itself. `Job::relayed` adds up what a copy used in earlier sessions since the
  user last started or continued it, so dropped connections do not get round the limit. `resume` in
  a new session is the user's word.
- A direct session has no such limit, and one that becomes direct may go on.

## Nothing waits for ever

- **No control:** what waits to be sent shows `Paused(NoControl)` after 5 s. It is not marked as
  paused, so the next session tries it again.
- **The host asks for the password again** (or refuses) and its engine says nothing for 4 s:
  `Paused(Disconnected)`. It is asked every 2 s, and stored copies go on once it answers.
- **Something needs an answer and the peer's engine is silent for 30 s:** the same.
- **A callback of the app panics:** `Paused(Other)` on both sides.

## Integrity

Every datagram is authenticated by the session. On top, SHA-256 per 4 MiB is computed while
reading and compared before writing goes on, which finds memory and logic errors. Nothing is hashed
up front, and nothing is read twice except the end of what is there when a copy goes on. A mismatch pauses the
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
- `job-<id>.at`: how far a send is, for a list without a connection.
- `in-<key>.log`: one JSON line per saved file and per checked block.
- `left-<key>-<folder>.json`: a folder with partial files whose drive was out when their copy was
  given up, or sent elsewhere. They are deleted when the drive is back (`sweep`, or the next session).

A copy has up to two partial files, `.pulsar-<key>.part` for a large file and `.pulsar-<key>.tmp` for
one of up to 4 MiB; the journal knows whether either was begun. A missing one leaves a note, as the
empty folder a drive is mounted on looks like a drive that lost it. The note goes when a partial
file was deleted, when something else the copy saved is seen there, or after 180 days. Nothing but
regular files of exactly these two names is deleted, whatever a note says. Nothing of a copy that
runs is deleted either: `sweep` leaves it alone however old its journal looks (a clock that was set
right meanwhile), and a note is only for a folder the copy is not in now, by whatever name the
drive came back (`same_folder`).

The next session with the peer starts what is left by itself, except what a user paused or what
needs something first (`NoSpace`, `NoControl`, ...): `resume` continues those, and
`Stored::reason` says which it is. A source that is gone for now (an unplugged disk, a share that is
offline) pauses with `Unreadable`, also in the middle of a copy; it is never taken for an empty
folder. The sender walks the tree again, and the receiver skips what it has.

**What the start tells.** With each session the app hears of everything unfinished with that peer:
`Waiting` for what goes on, `Paused(why)` for what does not, with sizes and progress. `stored` gives
the same without a connection.

**What the user says at once counts.** A status is told by the worker's thread, before the engine's
task has seen its end. So `pause`, `resume`, `cancel`, `answer`, or sending the same again, that
come while a worker ends (`Doing::Ending`, in this session or another) are kept in order
(`Pump::later`) and done when it has let go of its files; the last word counts. An app may call them
from `on_status` itself. A question to the peer that has no answer yet (`Get`) is taken back by
`pause` and `cancel`, also from another window (`Pump::open` looks at the stored job when the answer
comes). `cancel` counts from the call on (`store::give_up`): the same files sent next are a new
transfer with a new id. Sent again, or answered, while it waits for its turn, the newer choice
counts. A `Get` for something we still send means that our pipe is over for the peer,
if it ever answered on it: the `Reset` that said so was slower, or lost.

**The target is asked for each time.** `accept` is called whenever a transfer begins or goes on, with
the `Target` it answered when the copy began (`Offer::target`, and `going_on`). The `note` in it is the app's: the drive the
folder is on, say. An error with a reason that can change (`NoDrive`, `NoFolder`, `ReadOnly`,
`NoSpace`) pauses the copy and reaches the other side. Another folder than before starts it anew there;
what is complete at the old place stays. A folder that is gone is never made again while going on
(`NoFolder`): it was most likely a drive's.

**The end of the journal is never trusted**, whether the app was restarted or not: a drive that is
pulled out, or a power cut, loses what was written last and may leave zeros in its place. Partial
files are flushed every 64 MiB and files from 4 MiB when complete. When a copy goes on:

- the blocks after the last flush and the 8 before it are read back from the disk; if the first of
  these is bad, more before it. The partial file is cut where the good part ends.
- small files that were not flushed are read back and compared with their checksum when they are offered
  again: those of the last 120 s, and all of them when the app was restarted, or the copy had
  stopped because of the target. What differs is sent again and replaces itself.
- The doubt is in the journal until a file was looked at, so a second break does not forget it.
- What somebody wrote to a saved file since is theirs. The journal has the time each file got and when
  it was put in its place (`Record::since_saved`): a later change is an edit. The file then counts as
  copied; if the source changed as well, the new version gets a number (`save (1).txt`). Only a file
  nobody touched, or one of nothing but zeros (a power cut), is replaced. In an
  [update](#updating-a-folder) the user has agreed that what differs is replaced, so there it is.

What stays unseen: in one run of the app, a small file saved over two minutes before a copy
paused for another reason than the target, on a drive that had not written it by then. An app that
sees a drive go should make `before_write` or `accept` say so (`NoDrive`): then all are looked at.
And a drive that loses files after the copy was `Done`.

The space check counts only what is still missing.

**Which sources last.** A path is stored. A `Tree` (documents picked on Android) or a `filter` is known as
long as the app runs, so it goes on after a dropped connection. For a restart it needs a `key`, and
`Config::restore` makes it again from that. Without a key it ends as `Failed(SourceLost)` at the next
start; with a key the app does not know (yet), it is paused with `SourceLost`, and the app is asked
again with each session. Links into `/proc` and
`/dev/fd` (a file handle) mean another file later: they are not stored without a key, and never used
again from the stored path. A tree item without a time is sent from its beginning each time.

**Two windows on one host.** The engines of one process know each other by state folder and peer. A new
session takes over what runs, as the old one may be dead already. When a session ends, what it
left goes on in another one with the same peer at once. The workers of one transfer stand in line in
the order they were started (`work::Claim`, taken before the thread begins): a new one stops those
before it and waits until they have told their last status. `pause`, `resume`, `cancel` and `answer` work
from any of them.

The receiver offers `from` and the checksum of the block before it. The sender compares that with
its file and starts at 0 when it differs, so a source that changed is never glued to old data.

`sweep` deletes what is older than the app wants (two weeks is a good value), `forget_peer` belongs
to removing a pairing, `stored` and `discard` serve a list without a connection. A `Source` with a
filter is never sent without it: a lost filter could send what it hid.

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

**A new copy never overwrites anything.** A taken name gets a number: `Game (1)`, `save (1).txt`.
Single files always do that; a folder only when it is not [updated](#updating-a-folder). Taken means what the file system says, so `data` next to `Data` becomes `data (1)` on Windows and
both survive. The only file a transfer replaces is one it saved itself and nobody has written to, when the
source has changed since or a drive lost it. Limit: when the app dies between giving a file its name and noting it, that one file is
saved a second time with a number.

A file appears under its name only when it is complete and checked. Until then it is
`.pulsar-<key>.part` (or `.tmp`) in the target folder. Modification times and, between Unix
systems, the executable bit are kept. `Config::file_mode` gives every file the same permissions
instead (the PS5 needs 0755, and Windows has no bit to send).

A single file the system refuses to take (permissions, a virus scanner) is left out and reported as
`DiskError`; the rest goes on. On Windows a file that is in use for a moment is tried again.

## Updating a folder

A folder that is sent or fetched exists at the target: whoever started the copy chooses `NewCopy`
(`Game (1)`), `Update` or `Ask` (`Existing`; `Config::existing` or per call with `send_with` /
`fetch_with`). The default is `NewCopy`, so an app that has no prompt never gets stuck.

**The question.** `Offer` carries `existing`, the names of the folders at its top and the sender's
clock. The receiver asks `accept` for the target and looks whether one of these folders is there as
a real folder that may be updated. If so and the answer is `ask`, nothing is created, not even a
journal: a sender gets `Exists {folders}`, for a fetch the receiver is the one to ask. The pipe ends
with reset code 250, so a waiting transfer holds no place, thread or partial file. Both sides show
`State::Waiting` with `Status::question`; `answer_here` says who is asked. The starter's job keeps
it, over a new session and a restart of the app; the free functions `question` and `answer` work
without a connection. No answer means nothing happens. `resume` asks again, `cancel` on either side
ends it. An answer or `cancel` given through a `Transfers` whose session is over is stored for the next one.
At most 64 transfers of a peer wait for its user at once; more get `Busy`.

**Who may.** A guest updates folders of the host only when the host's app sets `Config::overwrite`;
it is asked with the real path of every folder and file before that is compared, created or replaced
(comparing tells a file's checksum), so it must refuse all that `accept` and `resolve` would hide.
Without it the guest gets new copies and no question. For a fetch it is optional: the user picked
the folder. The other side does not widen it: a fetch updates only a folder of the name that was
asked for, and only folders named in the offer are updated; anything else gets a free name.

**Is it the same file?** Reading 100 GB each time is no option, and size and time alone miss a
change whose time was put back.

1. Another size: changed.
2. Same size, **exactly** the same time (ms), and the source's file system saw its last change at
   least 3 s before the file was put here: the same, nothing is read. For the last part the sender
   tells the *change time* (`Entry::changed`: ctime, on Windows ChangeTime), which no ordinary program
   can set, corrected by the difference of the two clocks. Within the 3 s both may have been written
   at the same moment, as the saves of a game that runs on both sides. Without change times (FAT,
   exFAT, an app's own files as the source) the time here must be in whole milliseconds, as a copy
   sets it; one that a program left by writing nearly never is. Where the disk here keeps no exact
   times every file has such a time, so there it never decides.
3. Same size and anything else: the contents are compared by SHA-256 per 4 MiB block, each side
   reading its own disk. Files of one block send their checksum along in `Want`, so tens of
   thousands of touched files cost no round trip each. When all is the same nothing is written; the
   file gets the source's time and is known by step 2 the next time.

So on a disk that keeps no exact times (10 ms on exFAT, 2 s on FAT, measured with a probe file) each
update reads the files whose size is the same, on both sides, and sends nothing for them. A nearly
equal time used to be enough there, and left saves of a fixed size that differ. It still is for a
sender that cannot compare, up to 10 ms, as everything would be sent again else.

20 003 unchanged files, 1.3 GB, sender against receiver without a network, all in the cache of WSL
(`measure_update`): 0.5 s on ext4 (0.7 s before the rule), 1.9 s on exFAT and 2.5 s on FAT (0.8 and
0.7 s before), no file bytes sent. A real coarse drive adds the time it needs to read them all.

What stays unseen: a file
changed *at the target* with its size and time put back, a source without change times whose time
was put back, and a clock that was wrong while the first copy was made. The change time at the target
says when *anything* about the file changed, so two more stay unseen: a source changed with its time put
back, when somebody later touched the target's file too (`chmod`, a hard link, restoring a backup);
and folders that never were copies of each other but whose files got the same fixed time from an
installer or archive (npm: 1985), where a file of the same size differs and the target's is younger.

That the transfer itself saved a file before a break proves nothing: a power cut can bring the old one
back, and it may have been written to since. It is looked at like any other. And before a file that
compared equal gets the source's time, size, times and identity must be what they were before the
first byte was read; else, or if it was written to in the last 3 s, it is read once more, and left
(`Changed`) if it differs.

A sender may offer a file again that changed while it was read, three times in all. One that has the
same place compared more than 10 times in a transfer is not honest: the transfer ends (`Protocol`).

**Parts of large files.** A changed file over 4 MiB is compared the same way: `Begin {compare: n}`,
then the receiver tells `Sum {of: n}` for the blocks of its old file, 16 ahead, and the sender
answers each with `Same` or the data. Only blocks at the same offset are found; after an insertion
near the start everything behind it is sent. The new version is written in full next to the old
one, unchanged blocks copied locally and checked again, so it needs the file's size as free space
for a while. The blocks before the first difference are copied when that is found, which can take
minutes for 100 GB; `Progress` pauses meanwhile.

**Replacing.** The new version is complete, checked and flushed (`sync_data`) under its partial
name, then renamed over the old one, unless a link or a folder took its place
during the flush (`InTheWay`). So whatever interrupts it, a power cut included, there is the
old file or the new one. Unix permissions stay, the executable bit is added if the source has it;
with `Config::file_mode` replaced files get that mode, like new ones.

| Case | What happens |
| --- | --- |
| Only at the target | kept, never deleted, not reported |
| Dropped, paused, app restarted | goes on as an update without a new question; the partial file is kept |
| Cancelled | files done so far are new, the others old, the partial one is deleted; updating again finishes it |
| Disk full | `NoSpace`, old file untouched. The total is not checked in advance, as most of it may be there |
| Control lost | `NoControl`, as for every transfer; goes on with `resume` |
| Read-only file | left, reported (`Obstacle::ReadOnly`); not if the content is the same |
| File in use (Windows) | left, reported (`InUse`), the rest goes on. Looked at before anything is sent, and again when replacing, for up to two seconds. Elsewhere it is replaced; the program keeps the old one open |
| Link or junction inside | not followed, not replaced, reported (`InTheWay`) with all that belongs below it |
| File for a folder or the reverse | left, reported (`InTheWay`) |
| The folder itself is a link or a file | new copy, no question |
| Refused by `overwrite` | left, reported (`Refused`); the folder itself: new copy, no question |
| Name differs in case only | on a disk that ignores case it is that file: updated, `overwrite` sees its real name. Otherwise another file |
| Two source names, one here | folders are merged; the second file gets a number, and keeps it in later updates. One with that number that is known by its size and time alone may be the user's: if its content differs it stays, reported (`InTheWay`) |
| Old file written to meanwhile | its unchanged blocks are read twice; a difference leaves it and reports `Changed`. Written to after that: replaced |

Obstacles have the reason `DiskError` and `Problem::obstacle`; `Problem::text()` is the English
text. The transfer ends as `Done` with these problems, and sending the folder again copies only
what is left.

**Mixed versions.** The first version of this protocol ignores the new fields: as a receiver it
makes a new copy, as a sender it is updated from (files whose time differs are sent whole). It is
never sent `compare`, `Sum` or `Same`. Tested against `dbd0805` itself over a session, once, with a
harness that is not in the repo.

## Access

`Config::allowed` is asked before every burst and every incoming batch. `false` stops all copies in
both directions on both sides with `NoControl`; they do not go on by themselves. On a host it must
combine "this guest has control" with "still paired and connected". `forget_peer` ends what still
runs before it deletes the state. `accept` decides whether and
where an offer goes (also for a fetch, where `Offer::target` is what the user picked; `target_or`
helps), and must check `Offer::dest` against the folders the guest may write to.
`resolve` does the same for reading; hidden parts of a tree are a `Source::filter`. By default
everything is refused, so a client is asked for nothing unless its app says so.

At most 16 transfers per peer run on the receiving side, `Config::parallel` (3) on the sending one.
There is no size limit; what does not fit the disk (32 MiB are left free) pauses with `NoSpace`,
as early as the sender's count shows it, and goes on when there is room.

`Config::before_write` is asked before each file and folder that is made (once more after the end of
an unfinished copy was read back), each piece of up to 4 MiB and each rename, with the path, the `Target` and the transfer. An error stops the copy with that reason, on
both sides. After a write that failed it is asked once more, as the app may know better why.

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
