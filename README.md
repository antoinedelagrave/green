# airdrop-tui

Terminal UI for AirDrop on macOS. It watches the room for AirDrop receivers, shows what
each one reports about itself, and sends files, folders and URLs to one or several of them
without the AirDrop sheet.

## Install

Discovery and transfer come from the `airdrop` binary of
[zemse/macos-airdrop](https://github.com/zemse/macos-airdrop), which drives the private
Sharing.framework through sharingd. Install it pinned to the audited commit, then this:

    cargo install --git https://github.com/zemse/macos-airdrop --rev 6f1a9db --locked
    cargo install --path .
    airdrop-tui [FILE|URL]...

Set `AIRDROP_BIN` if that `airdrop` is not first on PATH (other tools use the same name).
The first scan asks for Bluetooth access for your terminal app; browsing ~/Desktop,
~/Documents or ~/Downloads needs Files & Folders access for it.

## Use

Run it with no arguments to just watch the room. The right pane shows everything the scan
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
by the backend in `~/.airdrop/known.json` and shown as "Name (remembered)". The backend
recognises the receiver again by its link-local network address, which can rotate (iOS
randomises it), so a label can go stale or, rarely, land on someone else's device.

**Nearby** (`tab`) is every Apple device heard over Bluetooth LE during the scan, strongest
signal first, with what its Continuity broadcasts say: the kind of device, AirDrop on or
off, and depending on the device, screen, lock, Wi-Fi, call or AirPods battery state. These
cannot be sent to and cannot be matched to receivers: Bluetooth and AirDrop use different
radios and different random identifiers that rotate. Devices never broadcast their names.
The decoding comes from reverse engineering; the parts the backend is unsure of are marked
"(unverified)". The signal (dBm) is a hint of distance, not a measurement: a phone in a
pocket reads as farther than it is.

## Design

Each backend call is its own process: the private framework delivers callbacks on the main
run loop, which the TUI's event loop also needs, and a crash in private API code stays out
of the terminal. The main thread owns all state and loops draw, input (100 ms), drain
messages; the scanner and one reader per transfer run on their own threads and report
through a channel.

| Module | Role |
| --- | --- |
| `backend` | process contract with `airdrop`: commands, JSON events, reports |
| `archive` | zipping the payload (`cp -c` staging, `ditto`) before it is sent |
| `peer` | receivers from a scan, their details, the filter match |
| `nearby` | Apple devices heard over Bluetooth, and what they broadcast |
| `browser` | the file picker |
| `input` | paths, URLs and dropped files into items |
| `app` | state and key handling |
| `ui` | drawing |

The backend is pinned to commit 6f1a9db, which was read before use: it only talks to
link-local AirDrop receivers (an empty `/Discover` request, nothing about you), scans
Bluetooth passively, and writes only `~/.airdrop/known.json`. Re-read it before bumping.

## Development

    cargo test                  # everything, about 4 s
    cargo test --bins           # unit and component tests only
    cargo test --test e2e       # the real binary in a pseudo-terminal
    cargo clippy --all-targets
    cargo fmt

The tests never touch AirDrop: every one runs against a shell script standing in for
`airdrop` (`src/testutil.rs`, `tests/e2e.rs`). Unit tests cover parsing and formatting;
component tests drive the app with keys and worker messages, run real subprocesses, and
render frames with Ratatui's `TestBackend`; the end-to-end tests run the binary in a
pseudo-terminal to cover terminal setup, crossterm's key and paste decoding, and terminal
restore on exit. Sending to a real device, the AirDrop code alert and Contacts Only
discovery need people and devices and are checked by hand.

## Acknowledgements

Discovery and transfer are done by [macos-airdrop](https://github.com/zemse/macos-airdrop)
by Soham Zemse (MIT license): the reverse engineering of AirDrop's private Sharing.framework
API, the `/Discover` probe and the Continuity decoding of Bluetooth advertisements all come
from it. airdrop-tui is a front end to it.
