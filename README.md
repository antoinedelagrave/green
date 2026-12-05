# green

Propagate data efficiently with a Terminal User Interface (TUI) for AirDrop. See who is around, send files, folders and URLs to several receivers at once.

Selected elements can be compressed automatically into one instance and sent with a custom name.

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
One binary, nothing else. The first start asks Bluetooth access for your terminal app.

### Terminal user interface (TUI)
```bash
green
```

- See who is around, live, with their model and AirDrop mode.
- Queue files, folders and URLs: drop them on the window, pick them in the file browser or type a URL.
- Send them to several receivers at once, zipped into one named file if you like.
- Follow each transfer, and cancel it.
- See the Apple devices heard nearby over Bluetooth.

Each box lists its keys in its bottom border.

### Command line interface (CLI)
The same, without a screen, for scripts and agents:
```bash
green list  # receivers around, with their ID
green send --to 8f3c21a9d0e4 photo.jpg https://example.com
```
`send` exits 0 only when every receiver got everything. Both take `--json` to pipe the command's output in a JSON file.

**Contacts Only** receivers answer without their name. A label you give one with `n` is remembered in `~/.airdrop/known.json` and shown as "remembered, unverified": it is matched by identifiers any nearby device can copy, so it is a hint, not an identity.

## How it works

The same binary runs in three roles. `green --agent` watches the room continuously (Bonjour, the AirDrop `/Discover` request, Bluetooth) and streams JSON snapshots to the TUI. `green --send ID ITEM...` sends to one receiver through the private Sharing.framework, one process per receiver. Separate processes keep the private API's callbacks off the TUI's event loop and its crashes out of your terminal. Anything a nearby device sends is treated as hostile input: bounded in size, depth and time.

## Development
```bash
cargo test  # unit, component and e2e tests
cargo clippy --all-targets -- -D warnings
```
The tests never touch AirDrop: they run against a fake agent script (`GREEN_AGENT`). Real
devices are checked by hand.

## Acknowledgements

green stands on [macos-airdrop](https://github.com/zemse/macos-airdrop) by Soham Zemse (MIT, `LICENSES/macos-airdrop-MIT.txt`): the reverse engineering of the private AirDrop API, the `/Discover` probe, the Bluetooth decoding and the store of known names. `src/agent/` and `src/peer.rs` are derived from its code.
