# green

Propagate data efficiently with a Terminal User Interface (TUI) for AirDrop. See who is around, send
files, folders and URLs to several receivers at once.

Selected elements can be compressed automatically into one instance and sent
with a custom name.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/demo-dark.gif">
  <img alt="green finds the receivers nearby, picks two items in its file browser, adds a link with u and sends all three to three receivers" src="assets/demo-light.gif">
</picture>

## Install

With Homebrew:
```bash
brew install antoinedelagrave/tap/green
```
Or from source, in a clone of this repository:
```bash
cargo install --locked --path .
```

## Usage
One binary, nothing else. The first start asks Bluetooth access for your terminal app. Open the terminal user interface using the CLI command:
```bash
green
```

Here are listed available actions and commands within the TUI. For instance, drop files on the terminal window, pick them with `f`, or type a URL with `u`. Mark receivers with `space` and
press `enter` to send files and folders.

| Key | Receivers | File browser (`f`) |
| --- | --- | --- |
| j / k | move between receivers | move |
| J / K | scroll the details | |
| <- / -> | | parent / open folder |
| space | mark a receiver | pick a file or folder |
| enter | send | open or pick |
| / | filter receivers | |
| u | add a URL to send (typed or pasted) | |
| tab | Nearby Apple devices heard over Bluetooth | |
| n | label a receiver that hides its name | |
| z | zip everything into one file for sending | |
| x, X X | remove the last item, clear all | |
| c | cancel transfers | |
| . / ~ | | dotfiles / home |
| q | quit | close |

**Contacts Only** receivers answer without their name. A label you give one with `n` is
remembered in `~/.airdrop/known.json` and shown as "remembered, unverified": it is matched
by identifiers any nearby device can copy, so it is a hint, not an identity.

## How it works

The same binary runs in three roles. `green --agent` watches the room continuously
(Bonjour, the AirDrop `/Discover` request, Bluetooth) and streams JSON snapshots to the TUI. `green --send ID ITEM...` sends to one receiver through the private Sharing.framework, one process per receiver. Separate processes keep the private API's callbacks off the TUI's event loop and its crashes out of your terminal. Anything a nearby device sends is treated as hostile input: bounded in size, depth and time.

## Development
```bash
cargo test  # unit, component and e2e tests
cargo clippy --all-targets -- -D warnings
```
The tests never touch AirDrop: they run against a fake agent script (`GREEN_AGENT`). Real
devices are checked by hand.

## Acknowledgements

green stands on [macos-airdrop](https://github.com/zemse/macos-airdrop) by Soham Zemse
(MIT, `LICENSES/macos-airdrop-MIT.txt`): the reverse engineering of the private AirDrop API, the `/Discover` probe, the Bluetooth decoding and the store of known names. `src/agent/` and `src/peer.rs` are derived from its code.
