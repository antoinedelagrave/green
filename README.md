# airdrop-tui

Terminal UI for AirDrop on macOS. It watches the room for AirDrop receivers, shows what
each one reports about itself, and sends files, folders and URLs to one or several of them
without the AirDrop sheet.

## Install

Discovery is built in. Transfers still come from the `airdrop` binary of
[zemse/macos-airdrop](https://github.com/zemse/macos-airdrop), which drives the private
Sharing.framework through sharingd. Install it pinned to the audited commit, then this:

    cargo install --git https://github.com/zemse/macos-airdrop --rev 6f1a9db --locked
    cargo install --path .
    airdrop-tui [FILE|URL]...

Set `AIRDROP_BIN` if that `airdrop` is not first on PATH (other tools use the same name).
The first start asks for Bluetooth access for your terminal app; browsing ~/Desktop,
~/Documents or ~/Downloads needs Files & Folders access for it.

## Use

Run it with no arguments to just watch the room. The right pane shows everything discovery
learned about the highlighted receiver, and `/` filters receivers by any of it (name,
model, codec, address...).

| Key | Receivers | File browser (`f`) |
| --- | --- | --- |
| j / k | move | move |
| space | mark (marked receivers get the items in parallel; with none marked, the highlighted one does) | pick a file or a whole folder |
| enter | send | open a folder, or pick a file |
| ← / → | | parent folder / open folder |
| / | filter (esc clears) | |
| a | add a path or URL (shell quoting, `~` expanded) | |
| . / ~ | | dotfiles / home |
| x | remove the last item | |
| X X | clear the payload: every item, zipping, finished transfer rows (running ones stay, `c` still cancels them) | X X too |
| tab | switch to Nearby, the Bluetooth view | |
| n | label a receiver that hides its name | |
| z | zip the payload, asks for the zip's name (z again: off) | |
| c | cancel running transfers | |
| esc | clear the filter | close |
| q, ctrl-c | quit | close (q), quit (ctrl-c) |

Files dropped on the terminal window are added. Picked files and folders are sent as they
are, a folder as a folder.

**Transfers.** Each row draws the link between your antenna and the receiver's: waves that
die out while connecting, a `?` blinking at their end while their prompt is up, then packets
crossing while the bytes received pile up at their end. That pile is the progress bar. The
stage and the pile come from the backend; the motion runs on the TUI's clock.

**Zipping the payload.** `z` asks for a name (default: the lone item's name, or `Archive`
as in Finder) and from then on every picked file and folder is sent as one `Name.zip`,
which unzips to a folder `Name/` holding them. URLs cannot go in a zip and are sent beside
it. `z` again turns it off. Two picked items with the same name would overwrite each other
in the zip, so such a send is refused.

`ditto` (Finder's "Compress") zips a single source, so the items are first gathered in a
staging folder with `cp -c`: clones on the same APFS volume (instant, no extra space), real
copies from another volume. Then `ditto -c -k --keepParent` zips it, keeping resource forks
and extended attributes in `__MACOSX`. This runs in the background (a row in the Transfers
pane); the sends start only once the zip is complete, and if zipping fails or you cancel,
nothing is sent. Each batch's zip lives in a temporary folder deleted when its transfers end
or the program exits.

Colors are the terminal's 16 ANSI colors, so they follow its theme: green for marked,
sent and open to everyone; yellow for Contacts Only, declined and warnings; red for
failures; blue for folders; cyan for keys, labels and the active pane. `NO_COLOR` turns
them off; bold, dim and reverse video still show the structure.

Receivers set to Contacts Only stay invisible unless you are in their contacts; an iPhone
on "Everyone for 10 minutes" falls back to Contacts Only afterwards.

**AirDrop codes** (macOS/iOS 26.2+, receiver on Everyone without you in its contacts): the
receiver taps "Get AirDrop Code", and macOS shows its own "AirDrop Code Required" alert on
this Mac. Type the code there; airdrop-tui never sees it. sharingd fails the transfer after
3 wrong codes, and the Transfers row says so. Sends time out after 300 s on this side, so a
code being read out is not cut off.

## Who is around

**Receivers** are what AirDrop itself sees: Bonjour services, asked through `/Discover`.
One in Everyone mode reports its name and model; one in Contacts Only mode answers but
withholds both, because the receiver decides what it reveals from its own contacts. No
setting on your side changes that. What you can do is `n`: give the receiver a label, kept
in `~/.airdrop/known.json` (the file `airdrop` uses too) and shown as "Name (remembered)",
before the receiver even answers. Discovery recognises the receiver again by its Bonjour
ID, host or link-local address, which a device can rotate (iOS randomises it) and anyone
nearby can copy, so a label can go stale or land on another device: "remembered" means
"seen with these identifiers", not a verified identity.

The same file keeps the names receivers report in Everyone mode, which is how a label-less
receiver is recognised after it switches to Contacts Only. That makes it a list of who was
near you: it is readable only by you (mode 600), and holds the 500 most recently seen
devices. A file it cannot read is never overwritten; names then live only until the next
start, and the status line says so.

**Nearby** (`tab`) is every Apple device heard over Bluetooth LE in the last 5 s, strongest
signal first, with what its Continuity broadcasts say: the kind of device, AirDrop on or
off, and depending on the device, screen, lock, Wi-Fi, call or AirPods battery state. These
cannot be sent to and cannot be matched to receivers: Bluetooth and AirDrop use different
radios and different random identifiers that rotate. Devices never broadcast their names.
The decoding comes from reverse engineering; the parts it is unsure of are marked
"(unverified)". The signal (dBm) is the median of the samples of the last 5 s, which ignores
the single deep fades reflections and bodies cause, and lags a moving device by a few
seconds. It is a hint of distance, not a measurement: a phone in a pocket reads as farther
than it is.

## Design

**Discovery** is the agent: this same binary run as `airdrop-tui --agent`, a child process
that lives as long as the TUI. It keeps everything open at once and reacts to callbacks
instead of scanning in rounds: a Bonjour browse of `_airdrop._tcp` (AWDL included), the
`SFBrowser` that wakes sharingd's AWDL discovery, and a CoreBluetooth scan. A receiver's
row appears as soon as Bonjour resolves one of its addresses, and each address gets its
own `/Discover` request at once, on its own thread; the first answer wins. A receiver that
did not answer is asked again after 5 s, then 10, up to every 60 s. Whenever something
changed (checked every 50 ms, about 100 ms in Low Power Mode, which stretches every timer), and at least every second, it prints a snapshot, one
JSON line in the shape `airdrop list --json --debug` prints, minus the `awdl` probe and plus
`probing` per receiver and `samples` per Bluetooth device. Measured with an iPad
in range: its row with its remembered name after 0.14 s, its `/Discover` answer after
0.44 s; the same receiver took 4.4 s through `airdrop list --wait 4`. The agent used under 2%
of one core (debug build), mostly on Bluetooth advertisements.

The cost is the one Finder's AirDrop window has while open: AWDL stays up, and it takes the
Wi-Fi radio to other channels part of the time, which shows as latency spikes on the Wi-Fi
network while airdrop-tui runs.

Everything a nearby device sends is hostile input. A `/Discover` reply is read under one
4 s deadline for the whole exchange, at most 64 KB, nested at most 16 deep (checked before
parsing, as the parser recurses); requests only go to link-local or private addresses of
`.local` hosts; at most 32 run at once, 256 receivers and 8 addresses per interface are
tracked. A request that fails in any way, even by panicking, reports back.

Each process boundary is deliberate: the private framework and CoreBluetooth deliver
callbacks on the main run loop, which the TUI's event loop also needs, and a crash in
private API code stays out of the terminal. The TUI starts a new agent when one dies or
stays silent for 10 s (30 s before its first line: macOS checks a new binary on its first
launch), after 2 s, doubling up to 60 s while agents die young. The agent
exits when its stdin closes, so it never outlives the TUI, however that ends. The TUI's
main thread owns all state and loops draw, input (100 ms), drain messages; the agent's
reader and one reader per transfer run on their own threads and report through a channel.

| Module | Role |
| --- | --- |
| `agent` | discovery: Bonjour (`dnssd`), `/Discover` (`probe`, `caps`), Bluetooth (`ble`), the AirDrop wake-up (`sharing`), names (`known`), state, decisions and snapshots (`room`) |
| `backend` | process contracts with the agent and with `airdrop`: commands, JSON events, reports |
| `archive` | zipping the payload (`cp -c` staging, `ditto`) before it is sent |
| `peer` | receivers from a scan, their details, the filter match |
| `nearby` | Apple devices heard over Bluetooth, and what they broadcast |
| `browser` | the file picker |
| `input` | paths, URLs and dropped files into items |
| `app` | state and key handling |
| `ui` | drawing |

The agent only talks to AirDrop receivers Bonjour reports, never to this Mac (an empty
`/Discover` request, nothing about you), listens to Bluetooth without sending anything, and
writes only `~/.airdrop/known.json` (with a `known.lock` beside it and short-lived
temporary files). `airdrop` is pinned to commit 6f1a9db, which was read before use; re-read
it before bumping. `plist` is pinned exactly: the depth check uses its unstable event
reader.

## Development

    cargo test                  # everything, about 4 s
    cargo test --bins           # unit and component tests only
    cargo test --test e2e       # the real binary in a pseudo-terminal
    cargo clippy --all-targets
    cargo fmt

The tests never touch AirDrop: every one runs against a shell script standing in for
`airdrop` and the agent (`src/testutil.rs`, `tests/e2e.rs`; `AIRDROP_TUI_AGENT` points the
binary at it). Unit tests cover parsing and formatting;
component tests drive the app with keys and worker messages, run real subprocesses, and
render frames with Ratatui's `TestBackend`; the end-to-end tests run the binary in a
pseudo-terminal to cover terminal setup, crossterm's key and paste decoding, and terminal
restore on exit. The agent's radio side (Bonjour callbacks, CoreBluetooth) needs devices
and is checked by hand: `airdrop-tui --agent` prints its snapshots, and closing its stdin
(ctrl-d) ends it. So are sending to a real device (with the agent running: the scanner no
longer pauses during sends), the AirDrop code alert and Contacts Only discovery.

## Acknowledgements

airdrop-tui stands on [macos-airdrop](https://github.com/zemse/macos-airdrop) by Soham
Zemse (MIT license): the reverse engineering of AirDrop's private Sharing.framework API, the
`/Discover` probe, the Continuity decoding of Bluetooth advertisements and the store of
known names all come from it. The agent's discovery is derived from its code, rearranged to
run continuously (license in `LICENSES/macos-airdrop-MIT.txt`), and transfers still go
through its `airdrop` binary.
