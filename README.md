# Sloplight

Streams single Windows apps to a Mac as native windows, plus regular game streaming.

- [crates](crates): the Sloplight client for macOS, Windows and Linux, written in Rust. It started as a fork of [Moonlight PC](https://github.com/moonlight-stream/moonlight-qt). The [launcher](crates/launcher) (GPUI) handles hosts, apps, pairing and settings, and runs the [streaming helper](crates/stream-helper) for each stream.
- [android](android): the Android client.
- [server](server): the Sloplight server, a hard fork of Nonary's Vibeshine (Sunshine-based). It is being rewritten in Rust, the finished parts are in `crates`.
- [moonlight-common-c](moonlight-common-c): the C parts of the protocol library that the clients and the server still use.

Upstream fork points are in [upstream_commits.txt](upstream_commits.txt).

## The client

It remains a regular Moonlight client for Sunshine, Apollo and GeForce Experience hosts. Most additions require a Sloplight server, and app windows are macOS only.

### App windows

Instead of the whole desktop, individual host windows can be streamed, each appearing on the Mac as a native window.

- Windows behave like native ones: position, size, stacking and focus stay in sync with the host, size limits and resize steps are respected, and title bar double-click follows the macOS setting.
- Menus, popups and dialogs become their own Mac windows.
- Trackpad scrolling and gestures are sent to a virtual precision touchpad on the host.
- `⌘O` opens a launcher for the host's Start menu apps. The selected app is started and its window streamed and focused.

All windows share a single stream: the host places them on a private virtual display and composites them into one video frame, which the client splits back into separate windows. Windows other than the focused one are updated at a lower frame rate, and the stream drops to one frame per second while idle. The Efficient preset also encodes them at lower quality, so their changes take fewer bits. The focused window keeps full quality.

### Input

- Key repeat follows the macOS repeat delay and rate, and repeats are marked as such for the host.
- The host keyboard layout follows the Mac's input source.
- Two-way clipboard sync.

### Apollo extensions

Ported from [Artemis Qt](https://github.com/wjbeckett/artemis):

- Pairing with a one-time password.
- Launching apps by UUID.
- Virtual display, fractional refresh rate and render scale launch options.
- Server commands, and the client's permissions shown in the host details.
- An in-stream quick menu (`Ctrl+Alt+Shift+\`, or `Select+L1+R1+Y` on a gamepad).

Sunshine and GeForce Experience hosts ignore these.

### Other changes

- Lower client-side latency on macOS: the Metal renderer keeps three drawables, and streaming threads run at user-interactive priority.
- A "Capture on present" option that requests the server's low-latency VRR capture.
- A headless `--stream` mode for end-to-end latency tests.

## Building

With Nix, on macOS and Linux:

```sh
nix build        # result/bin/sloplight
```

For a Mac app, `nix develop -c crates/launcher/scripts/bundle-macos.sh` builds `target/Sloplight.app`.

Without Nix, download the libraries first:

- macOS: `crates/launcher/scripts/setup-deps.sh`, then `crates/launcher/scripts/bundle-macos.sh`
- Windows: `crates\launcher\scripts\setup-deps.ps1`, then `crates\launcher\scripts\bundle-windows.ps1`, which builds `target\Sloplight-windows-x64.zip`

Use `nix build` rather than `nix build path:.`, which copies the entire working tree, including the multi-gigabyte `target` and the server's submodules, into the Nix store.

Server: `git submodule update --init --recursive server`, then follow [server/README.md](server/README.md#building).

Releases are tagged `sloplight-v*` (client) and `server-v*` (server).

## License

GPL-3.0, same as Moonlight.
