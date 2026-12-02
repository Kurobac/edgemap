# edgemap — Project Status (2026-12-02)

## Overview

UHID proxy for DualSense and DualSense Edge controllers (PID 0x0CE6 / 0x0DF2) over USB or Bluetooth source hidraw. Two binaries: `dseuhid` (system daemon) and `edgemap` (user CLI). Reads physical DualSense input via `/dev/hidraw`, decodes it through a source codec, applies mappings from source frames and monotonic timing deadlines, and emits a virtual USB HID target through `/dev/uhid`. Native Sony behavior is preserved through explicit codec paths rather than unconditional raw passthrough.

Written in Rust. Zero async runtime. Single epoll loop. The recommended root service hides physical controller nodes. Non-root operation is unsupported and leaves those nodes visible. Kernel compatibility: tested 7.0, should work 6.7+, may work 5.12+.

Bluetooth HD haptics use a four-channel PipeWire sound device managed by the user
daemon. It follows the controller session in all three output modes. Experimental speaker playback is opt-in.

## Version History

| Tag | Commit | Summary |
|-----|--------|---------|
| v0.0.1 | `373efce` | Pure UHID proxy — all HID features confirmed working |
| v0.0.2 | `27ae79a` | Basic remap (Cross→Circle test rule) + byte position fix |
| v0.0.3 | `bc6defa` | TOML config system + 12 bugfixes + log cleanup |
| v0.0.4 | `d9f54b7` | 41 unit tests + hardened device detection |
| v0.0.5 | `40fcbe4` | Touchpad split mode + missing-button warnings |
| v0.0.6 | `9aa83b8` | Hot reload (SIGHUP) + trigger analog transfer fix |
| v0.0.7 | `6616c24` | Turbo (hold-to-repeat) + `none`→`block` rename + SIGHUP startup fix |
| v0.0.8 | `d294917` | Code cleanup: 0 warnings, 43 tests, AGENTS.md, StickDir naming |
| v0.0.9 | `98299bb` | **Three-layer pipeline refactor** (L1 filter → L2 generate → L3 output) |
| v0.0.10 | `1cfcd2b` | **Combo** (modifier key combinations, L1 suppress + L2 inject) |
| v0.0.11 | `0e8186f` | **Macro** (timed key sequences, hold & single modes, combo→macro) |
| v0.1.0 | `2264e94` | **Feature complete**: turbo + combo + macro + remap, 3-layer pipeline, --config-path, systemd unit |
| v0.2.0 | `7bfa313` | **edgemap CLI**: validate, create-config, reload, switch-config; FIFO + subcommand refactor; bugfixes #32-#37 |
| v0.3.0 | `e78dc94` | **edgemap daemon**: auto-create config, alive-detect dseuhid, auto-inject remap on connect |
| v0.4.0 | `43ff3f5` | **edgemap profile auto-switch**: process matching (comm/cmdline), mtime hot reload, notify-send |
| v0.4.1 | `c6a71c3` | **singleton detection**: PID file + kill(0) for dseuhid + edgemap, BUGFIX.md |
| v0.4.2 | `b6967dc` | **PKGBUILD + GPLv3**: packaging, user service, install scripts, bugfixes #48-#49 |
| v0.4.3 | `d3102f6` | **Documentation**: README.md, annotated config template, bugfix consolidation (STATUS.md → BUGFIX.md) |
| v0.4.4 | `8cf87d4` | **Bugfix #50**: detect dseuhid restart via PID change |
| v0.5.0 | `fdee1eb` | **GUI config editor** (PyQt6): UI shell — two-column layout, remap/turbo/combo/macro editing, profile quick-switch, toolbar |
| v0.5.1 | `1fdf001` | **Hotplug fix (#58)**: dseuhid writes /run/dseuhid/connected, edgemap re-injects config on USB reconnect |
| v0.5.2 | `0b954fc` | **Deferred validation + hotplug redo**: profile config validated at injection time; connected/disconnected marker content; bulk validate; version=2 check |
| v0.6.0 | `6a47e24` | **GUI config editor (PyQt6)**: full Save/Save As, edgemap.toml editor, profile quick-switch, toolbar, keyboard shortcuts, macro/combo editors |
| v0.7.0 | `7ec92d0` | **Regular DualSense support (0x0CE6)**: device detection for both DS and DSE; HID report descriptor read from physical device via HIDIOCGRDESC; `force_dualsense` config option to virtualize as regular DS |
| v0.7.1 | `10f1fbb` | **GET_REPORT cache (0x05 calibration, 0x20 firmware)**: read calibration and firmware reports from physical device on startup; skip 0x09 (MAC address) to avoid sysfs naming conflict (BUGFIX #63) |
| v0.7.2 | `6919430` | **Cleanup + fixes**: remove dead code (monitor, touchdemo, trigger_reload, dualsense_usb_descriptor); FIFO buffer 256→4096 (#65); GUI closeEvent unsaved changes prompt; BUGFIX #64 (Cargo incremental build cache) |
| v0.7.3 | `143f1c5` | **Bugfixes**: dup_fifo_fd() missing exit on dup failure (#66); duplicate return{} in load_config (#67); /run/dseuhid/connected cleanup on shutdown + waiting-for-device log (#68); turbo toggle vs physical button press override (#69) |
| v0.7.4 | `e6b5209` | **Bugfixes**: re-restrict hidraw after suspend/resume udev reset (#70, #71); non-root daemon spam prevention + cooldown; FIFO command confirmation output; zsh completions; notify-send app name grouping; GUI taskbar icon fix; turbo source as combo key comment |
| v0.8.0 | `f56968c` | **Keyboard target**: uinput keyboard device for `key:xxx` targets; remap/combo/macro step → keyboard; GUI KeyboardPicker with 106 keycodes; split touchpad→keyboard; turbo+keyboard pipeline fix; six bugfixes (#72-#76); 143 tests (+8) |
| v0.9.0 | `53323f8` | **Code review cleanup**: strict config fields; analog write deferred to Phase 2; SIGHUP reload removed; UHID/uinput write error checking; 149 tests (+6) |
| v1.0.0 | `4bef496` | **Stable release**: `output_device` enum, USB-only detection, UHID state tracking, hardened reload/install/keyboard/ACL failure paths; 153 tests |
| v1.0.1 | `35894d3` | **Path and GUI hardening**: strict XDG/HOME handling, stable passthrough/keyboard/macro editor state, safe TOML/profile serialization, macro reference integrity, GUI CI; 158 Rust + 19 GUI tests |
| v1.0.2 | `4006227` | **DualShock 4 target Beta**: GUI entry and docs for `output_device = "dualshock4"`; native DS4 Proton compatibility notes point to the DS4 UHID MI_03 identity patch in `proton-eg-patch`; 158 Rust + 20 GUI tests |
| v1.1.0 | `02aeccc` | **Bluetooth source support**: DS5/Edge BT input, BT main-output forwarding, BT GET_REPORT cache, DS5 gyro cadence pacer, codec/error-handling cleanup, safer hot reload; 195 Rust + 21 GUI tests |
| v1.2.0 | `88824b7` | **Event-driven daemon coordination**: libudev hotplug, signalfd shutdown, acknowledged Unix seqpacket IPC, atomic daemon locks, transactional startup/reload handling; 218 Rust + 21 GUI tests |
| v1.2.1 | `b22c909` | **Control-plane hardening**: generic config errors, bounded regular-file loading, client/request limits, and systemd resource ceilings; 223 Rust + 21 GUI tests |
| v1.3.0 | `f17697e` | **Architecture and GUI overhaul**: content-based config switching, responsibility-focused Rust modules, capability-driven Python package, and unified release tooling; 171 Rust + 30 GUI tests |
| v1.3.1 | `1104b24` | **Correctness and release hardening**: split touch handling, strict config/daemon state, ownership-aware deadline scheduling, corrected defaults and durable GUI saves, and verified release payloads; 240 Rust + 35 GUI tests |
| v1.4.0 | `2325198` | **Bluetooth HD haptics**: automatic PipeWire audio bridge, output-aware audio lifecycle, configurable controller buffering, and optional experimental speaker playback |
| v1.5.0 | `ed5af02` | Per-profile audio haptics, Bluetooth haptics in DS4 mode, fewer repeated Bluetooth writes, and continuous device-node restrictions during output model changes |
| v1.6.0 (prepared) | — | More responsive USB input during bursts of game output, paced Bluetooth controls, and automatic Bluetooth audio capture recovery |

## v1.6.0 Release Notes

### Behavior changes

- Bluetooth rumble, lighting, and trigger commands now share an initial burst of three writes and a sustained rate of 30 writes per second. When a game changes an effect faster than that, the controller receives its latest pending value. Bluetooth audio haptics use a separate path.
- `dseuhid` can now start under a dedicated service account with device and runtime-directory access. Running as root remains recommended.

### Bug fixes

- USB input could lag in *GTA V Enhanced* during bursts of rumble, lightbar, or trigger updates. The proxy now handles waiting input before sending the next queued USB write in all games.
- Bluetooth microphone packets could cause phantom button presses, stick movement, or motion input.
- Adaptive triggers could retain resistance when switching away from a virtual DualSense or DualSense Edge.
- Mapped keyboard shortcuts such as Shift+A now press modifiers first and release them last when both keys change in the same frame.
- Games using the virtual DualShock 4 now receive the final finger lift from the touchpad.
- Unplugging a controller during discovery or initialization now returns `dseuhid` to waiting for a controller.
- Bluetooth haptics could stay silent after audio capture failed. The user service now retries while the controller is ready and logs a recurring identical error once.
- `edgemap switch-config` now confirms an output model change when the replacement controller is ready and reports `rebuild-failed` if startup fails.
- HID clients now receive the requested report ID and descriptor-defined size in DualSense placeholder feature replies. Input and Output report requests no longer receive feature data.

## v1.5.0 Release Notes

### New features

- Added `force_audio_haptics` to mapping configs to keep grip motors in PCM mode when games send rumble commands.
- Bluetooth `dualshock4` output now accepts PCM haptics on the rear channels of the `edgemap.dualsense` PipeWire sink.

### Behavior changes

- Worked around UHID output queue saturation observed in *Assassin’s Creed Shadows*. Bluetooth `auto` and `dualsense` output now filters identical lightbar-only and both-triggers-off reports within a 100 ms window per report type.
- Switching `output_device` now keeps physical evdev and hidraw nodes restricted throughout the UHID rebuild.

## v1.4.0 Release Notes

- Added native audio-based HD haptics for Bluetooth DualSense and DualSense Edge. `edgemap daemon` creates a four-channel PipeWire sound device and forwards the rear channels through the Bluetooth PCM transport. The audio endpoint follows the selected DualSense identity; games requiring HID/audio ContainerId association can use the corresponding patch from [proton-eg-patch](https://github.com/Kurobac/proton-eg-patch).
- Audio availability follows `output_device`: `auto` preserves the physical DualSense/Edge identity, `dualsense` uses the regular DualSense identity, and `dualshock4` disables the virtual audio sink and PCM endpoint. Disconnects and output-mode changes clean up the audio session; switching back to a DualSense target recreates it.
- The controller haptics buffer defaults to `64` for stable short effects. `DSEUHID_BT_HAPTICS_BUFFER` on `dseuhid` accepts decimal values from `1` to `255`; restart the daemon to apply a change. The buffer value is a protocol setting, not a duration in milliseconds.
- Added opt-in experimental controller speaker playback with `EDGEMAP_SPEAKER_DEMO=1` on `edgemap daemon`. Front-channel speaker audio and rear-channel haptics can play together. `libopus.so.0` is loaded when this feature starts; native game speaker behavior remains unverified.
- Bluetooth audio requires PipeWire and `pw-cat`; Opus is an optional speaker dependency. The installer warns when `pw-cat` is missing. Upgrade both binaries together and restart both services because the control protocol now includes the audio device model.
- Improved audio lifecycle handling during configuration changes and receiver shutdown, and corrected queued audio timing after overflow. Removed `LimitCORE=0` from the service units so core-dump limits follow system defaults.
- Expanded regression coverage for codec boundaries, configuration transactions, controller/session lifecycle, GUI save failures, and Bluetooth audio. The default suite contains 279 Rust tests and 44 GUI tests, with four additional Rust tests requiring a dedicated PipeWire or dependency-isolation environment.

## v1.3.1 Release Notes

- Split touchpad children are derived from the decoded DS5 report before the physical snapshot, so left/right turbo, combo, gamepad, and keyboard mappings observe presses and releases exactly once. Compilation detects split mode first and excludes the parent/children from the generic mapping pass.
- Configuration validation and compilation share typed target parsing. CLI/config creation reject ambiguous input, profile selection preserves TOML declaration order, and the edgemap daemon separately tracks selected, effective, and failed configurations so an unacknowledged or invalid candidate cannot become live state. Runtime watches resynchronize from filesystem/socket state after races or inotify overflow.
- Remap, combo, and macro producers now contribute to one `OutputIntent`: digital buttons and keyboard keys use ownership unions, while trigger analog values use the maximum contribution. Releasing one producer no longer clears an output still owned by another.
- Turbo, macro transitions, and Bluetooth repeat share one monotonic one-shot timerfd. Late wakeups advance directly to current phase without catch-up reports, and each timer turn emits at most one due target report.
- `GamepadState::default()` uses neutral sticks, the DualSense headphone flag is decoded as active-high for USB and Bluetooth, GUI atomic saves fsync the parent directory after replacement, and the packaged launcher requires Python 3.11 or newer.
- Hardened release staging and installer boundaries. Staging refuses existing or aliased output directories and cleans up only directories it created; the installer explicitly requires root, uses fixed system paths, rejects `DESTDIR`, and CI exercises install, upgrade, and uninstall on a disposable runner.
- CI pins third-party actions and enforces formatting, locked Rust build/tests, Clippy with warnings denied, release-tag validation, the fixed-path installer test, and the Python 3.11 GUI suite. Tagged builds test the same release binaries that are staged, and every payload includes the canonical GPLv3 `LICENSE`.
- Current automated suite: 240 Rust tests (101 library, 96 `dseuhid`, 26 `edgemap`, 17 CLI integration) plus 35 GUI tests.

## v1.3.0 Release Notes

- Replaced path-based runtime configuration loading with a bounded content transfer. `edgemap switch-config` reads and validates a regular file up to 64 KiB under the caller's permissions, then sends its source label and complete TOML content in one seqpacket; dseuhid never opens the client-provided path.
- Added `ActiveConfig` so output-device-driven UHID recreation reuses the exact configuration content that was acknowledged, even if the source file changes afterward.
- Removed the `reload` request, CLI command, zsh completion, and systemd `ExecReload`. Runtime configuration now has one transactional operation: `switch-config`.
- Hardened runtime failure handling and validation. Invalid BT repeat settings now fail at startup, CLI output streams are deterministic, broken UHID infrastructure returns a fatal status for systemd restart, controller-open retries are limited to disconnect races, and uinput setup rejects incomplete capabilities.
- Added a shared package library and split the daemon, proxy, codec, device, config, control, and edgemap binary into responsibility-focused modules without changing the external protocols or configuration format.
- Split the GUI source into `gui/edgemap_gui/` and added the stable `edgemap capabilities` TOML contract. Packages install the source as a private Python module tree with a small `edgemap-gui` launcher; no generated zipapp is tracked.
- Added a shared release-tree staging script and a straightforward, cwd-independent installer/uninstaller with payload preflight, mandatory root, fixed system paths, direct GUI package replacement, and exact-file removal. `DESTDIR` is intentionally unsupported; CI exercises the real fixed-path install/uninstall flow on its disposable runner.
- Test suite: 171 Rust tests (82 library, 67 dseuhid, 13 edgemap, 9 CLI integration) plus 30 GUI tests.

## v1.2.1 Release Notes

- Prevented root-readable file contents from being reflected through control-socket configuration errors. Load, validation, and mapping failures now return fixed category messages and omit untrusted parser details from the system journal; local `edgemap validate` retains detailed diagnostics under the caller's permissions.
- Restricted configuration loading to regular files no larger than 256 KiB. Files are opened nonblocking, checked through the opened descriptor, and read through an independent hard limit so FIFO/device nodes are rejected and zero-length pseudo-file reads remain bounded.
- Limited the control server to 16 active clients, bounded accept work, and one delivered request per outer event-loop turn. Excess clients receive `busy` and are closed without disturbing existing connections; per-client hello or epoll-registration failures remain isolated.
- Added `MemoryMax=64M`, `TasksMax=32`, `LimitNOFILE=128`, and `LimitCORE=0` to both systemd services as final containment boundaries without throttling the HID processing path.

## v1.2.0 Release Notes

- Replaced periodic hidraw probing with libudev enumeration and hotplug monitoring. dseuhid waits for initialized hidraw/input nodes before opening or hiding them, avoiding races with udev permission setup and repeated device wakeups.
- Routed SIGINT/SIGTERM through signalfd in both daemons. Device waits, retry delays, the active proxy loop, and edgemap monitoring now share interruptible poll/epoll shutdown paths.
- Replaced `/run/dseuhid` PID, FIFO, and state files with `/run/dseuhid/daemon.lock` plus the versioned Unix `SOCK_SEQPACKET` endpoint `/run/dseuhid/control.sock`. Commands receive explicit acknowledgements or structured errors, and connected clients receive complete `uhid_ready`/`needs_config` state snapshots.
- dseuhid and edgemap now use kernel `flock` ownership for atomic single-instance enforcement. PID text remains diagnostic only and is no longer used as a liveness oracle.
- edgemap keeps a persistent control connection and reacts immediately to daemon restart, controller reconnect, UHID recreation, and socket replacement. Process-profile matching remains a 3-second timer, while `edgemap.toml` reload and runtime state are event-driven.
- `reload` and `switch-config` are transactional and reject requests while no active Proxy is ready. Success is reported only after load, validation, mapping construction, and live-state commit complete; failures preserve the previous mapping, path, and runtimes.
- `-c` startup configs are loaded, validated, and converted before device discovery, so invalid configuration or `output_device` values fail before physical nodes are hidden or UHID is created.
- Hardened failure isolation and cleanup: fatal proxy errors no longer enter reconnect paths, device-node restoration is preserved across setup failures, and edgemap recovers its config watch after directory replacement while treating unrecoverable monitor loss as fatal.
- Simplified Proxy construction with named initialization, an explicit optional config path, a typed feature-report cache, and shared turbo/combo/macro runtime construction for startup and reload.
- Upgrading requires matching dseuhid and edgemap binaries; restart both the system `dseuhid` service and user `edgemap` service after installation.

## v1.1.0 Release Notes

- DS4 target GUI warning: selecting `DualShock 4 (Beta)` now shows a reminder that some native DS4 games under Proton may require the patched Proton build.
- GUI test coverage: 21 tests with DS4 selection warning and existing-config no-warning coverage.
- Codec/error-handling cleanup: source/physical/target codec boundaries, no raw forwarding on decode failure, stricter UHID event validation, unified hidraw disconnect handling.
- DualSense / DualSense Edge Bluetooth source support: BT input report 0x31 decodes into `ControllerFrame`; virtual targets remain USB UHID.
- Bluetooth physical main output forwarding: DS5/DS4 USB target output is converted into DS5 BT 0x31 output with sequence tag and CRC. Rumble, lightbar, player LED, mic LED, and adaptive trigger payloads are raw-carried through this path.
- BT GET_REPORT cache for 0x05/0x20 is supported with feature CRC32 seed 0xA3 validation; 0x09 physical MAC is still skipped.
- BT SET_REPORT / vendor feature-report forwarding remains unsupported by design for now; known WebHID vendor/test commands and Genshin Impact's feature report 0x08 are debug-logged and dropped. Hardware rejected a naive 0x08 HIDIOCSFEATURE transfer even with a feature CRC tail, so this needs real BT traces before implementation.
- Added `docs/BT_GYRO_INVESTIGATION.md` to record the Genshin BT-source gyro investigation. BT source → DS5 USB target now normalizes UHID input cadence with fixed-rate seq-only repeat by default at 1000Hz; repeat frames advance `raw[7]` but keep the sensor timestamp unchanged. A 250Hz retest also avoids the original severe drift, so cadence stability appears more important than raw rate. `DSEUHID_BT_DS5_USB_REPEAT_HZ` overrides the DS5 target rate, and `DSEUHID_BT_DS5_USB_REPEAT_MODE=passthrough` restores one UHID input per physical BT input. BT source → DS4 USB target repeat is available as an opt-in via `DSEUHID_BT_DS4_USB_REPEAT_HZ`.
- Hot reload and switch-config now keep the previous live config/path on load, validation, or mapping-build failure.
- Output and report diagnostics now log report size/id and distinguish GET_REPORT physical cache from target fallback.

## Implemented Features

### Core UHID Proxy
- Virtual USB HID target via `/dev/uhid` (UHID_CREATE2)
- Physical hidraw read → `SourceCodec` decode → `ControllerFrame` → L1/L2 mapping → `TargetCodec` encode → UHID_INPUT2
- Game output report (rtype=1) → `TargetCodec` decode → `PhysicalCodec` encode → physical hidraw write
- GET_REPORT served from physical feature-report cache, target seed data, or target fallback
- SET_REPORT replies through UHID; physical forwarding is selected by `PhysicalCodec`
- USB and Bluetooth sources are supported for DS5/Edge; all virtual targets are USB UHID targets
- Physical device node hiding: `chmod 000` + `setfacl -b`, restore on exit
- ACL save/restore (getfacl → setfacl)

### Gamepad Features (all confirmed working)
| Feature | Status | Tested with |
|---------|--------|-------------|
| Buttons / sticks / D-pad | ✅ | Steam controller test, KDE, WebHID tester |
| Gyroscope / accelerometer | ✅ | WebHID tester, Steam test |
| Touchpad (single finger) | ✅ | WebHID tester |
| FN / back paddle buttons | ✅ | KDE, WebHID tester, monitor tool |
| LED / player indicators | ✅ | WebHID tester |
| Rumble | ✅ | SDL games |
| Adaptive trigger FFB | ✅ | CP2077 |
| BT main output | ✅ | WebHID tester (rumble, lightbar, player LED, mic LED, adaptive trigger) |
| HD haptics | ✅ | 原神 (Genshin Impact), CP2077 |
| Steam Input bridge | ✅ | Steam games |
| SDL / evdev | ✅ | Non-Steam SDL games |
| Hotplug (USB) | ✅ | Unplug → reconnect → auto-resume |

### Button Remap System
- **Remap**: source button → target button (all standard buttons)
- **TriggerFull**: source → L2/R2 fully depressed (analog = 255)
- **Stick**: source → 8 fixed stick directions (LS/RS up/down/left/right)
- **Block**: source → disabled (`remap = "block"`)
- **Self-map**: source → same target (passthrough, used in default config)
- All standard + Edge buttons supported as source (excluding mic)
- Edge buttons excluded from target options
- All 22+ buttons listed in default config

### Touchpad Split Mode
- `[touchpad] remap = "split"` enables left/right partition
- Coordinate parsing: `buf[33..36]`, x from bytes 34-35, y from bytes 35-36
- Left half (x < 960) → `touchpad_left`, right half (x ≥ 960) → `touchpad_right`
- Both sides must be configured; no partial config allowed
- Touchpad side-buttons excluded from target menu

### Configuration System
- TOML format (compatible with edgemap's field layout)
- `[button_name] remap = "target"` sections
- Validation: unknown source buttons, unknown targets, split mode rules, combo/macro rules
- Default config auto-generated under `$XDG_CONFIG_HOME/edgemap` (default: `~/.config/edgemap`)
- Missing section warnings (all 22 buttons checked at startup)
- Case-sensitive section names (uppercase rejected)

### Runtime Config Application
- `edgemap switch-config` reads and validates a regular file up to 64 KiB under the user account, then sends its source label and complete TOML content in one acknowledged seqpacket
- dseuhid parses, validates, builds, and commits the received content without opening the source path
- `Arc<RwLock<MappingConfig>>` — read lock per source/timer transform, write lock on a successful config apply
- Failed in-place applies keep the previous live content, mapping, runtimes, and output-device setting
- Debug snapshots, cached controller/repeat state, and held keyboard output are cleared; turbo/combo/macro runtimes are rebuilt after a successful apply
- Output-device changes recreate UHID from the retained `ActiveConfig` content. The proxy acknowledges the change after kernel startup or reports `rebuild-failed` if startup fails.

### Turbo System
- **Turbo (hold-to-repeat)**: hold source → optional delay → toggle source at interval_ms for L2 processing
- State machine in `src/proxy/runtime.rs`, orchestrated by the fd-free transforms in `src/proxy/pipeline.rs`; it reads the physical snapshot and runs in L1
- Source suppression: physical digital + analog state is cleared before the toggled source is generated
- Config: `turbo = true`, `turbo_interval_ms` (default 100ms), `turbo_delay_ms` (default 0ms)
- Self-turbo: `[cross] turbo=true` (no remap field) → target = cross itself
- All standard/Edge buttons supported as turbo source

**Turbo edge cases actively rejected:**

| Config | Reason |
|--------|--------|
| `[l2] remap="l2" turbo=true` | Trigger self-map × turbo (analog conflict) |
| `[l2] remap="r2" turbo=true` | Trigger swap × turbo (analog transfer conflict) |
| `[l2] turbo=true` (no remap) | Implicit self-map = trigger self × turbo (same as above) |

**Turbo edge cases allowed:**

| Config | Behavior |
|--------|----------|
| `[l2] remap="l2_full" turbo=true` | Turbo toggle of full L2 press (analog=255/0) |
| `[l2] remap="cross" turbo=true` | Turbo toggle of digital cross (L2 analog cleared) |
| `[cross] remap="l2" turbo=true` | Turbo toggle of digital L2 (analog=0, only digital) |
| `[cross] turbo=true` (no remap) | Self-turbo: cross toggle itself |
| `[cross] remap="block" turbo=true` | Turbo toggle consumed by block L1 filter (no visible output; toggle drives combo key) |

### Pipeline Architecture
Three-layer source/timer processing model:
```
Source codec: hidraw bytes → ControllerFrame
Layer 1 (physical filter): touchpad split → physical snapshot → TURBO → combo detection → BLOCK → freeze(L1)
Layer 2 (virtual generate): macro detection → REMAP/combo/macro intent collection → ownership reduction → keyboard desired-state sync
Layer 3 (output): TargetCodec::encode_input → UHID_INPUT2
```
- **Touchpad split** derives the left/right child before the physical snapshot, so child turbo runtimes observe the real press lifecycle
- **Turbo** runs in L1 before freeze: reads physical snapshot, writes to state
- **Combo detection** runs in L1 before block and suppresses modifier + key
- **Block** (`remap="block"`) now in L1: clears digital + analog (L2/R2)
- **Remap** (`MappingConfig::collect`) reads frozen L1 and contributes to a shared `OutputIntent`
- Combo and macro injection run after remap; digital/keyboard owners are unioned and trigger analog contributions are reduced by maximum
- `KeyboardDevice::sync` diffs the complete desired key set against successfully held keys, preserving shared owners and retrying failed transitions
- Source transforms cache the latest frame. Timer transforms advance active runtimes without observing new source edges, preventing deadline ticks from retriggering macros
- Turbo, macro, and Bluetooth repeat deadlines arm one `CLOCK_MONOTONIC` one-shot timerfd; late wakeups skip catch-up reports and each timer turn emits at most one due target report

### Codec Architecture
- `SourceCodec` owns physical input report decoding and input report size.
- `ControllerFrame` carries `GamepadState`, optional motion data, and the source report backing.
- `TargetCodec` owns virtual target input encoding, target output decoding, USB identity, and target GET_REPORT seed/fallback behavior.
- `PhysicalCodec` owns physical output encoding, SET_REPORT forwarding policy, and which physical feature reports are safe to cache.
- DS5 USB target keeps the DS5 USB source report as backing where possible. DS4 target converts input/output through DS4-specific USB report code.
- DS5/DS4 USB byte layout helpers live in their protocol-specific `src/codec/` modules; transport-neutral controller state lives in `src/model.rs`.
- DS5 BT source input uses a BT-specific codec and USB-compatible backing; DS5 BT physical output wraps USB target output into the 0x31 Bluetooth main-output envelope. BT physical GET_REPORT cache validates the 0xA3 feature CRC and keeps full-size 0x05/0x20 reports for the USB virtual target.
- Bluetooth audio uses 3 kHz signed 8-bit stereo haptics in `0x32` reports; experimental speaker playback combines haptics and Opus in `0x36` reports. The proxy enables the PCM endpoint for Bluetooth sources in all output modes.

### Error Handling Policy
- Bad or short input frames are dropped. They are not raw-forwarded to the virtual target.
- Single output or feature-report failures reply with an error or drop that request while the input path keeps running.
- hidraw disconnect errors (`EIO`, `ENODEV`, `ENXIO`) stop the current proxy and wait for reconnect.
- Malformed UHID events, UHID read errors, and UHID input write errors stop the current proxy loop.
- Startup config, required daemon setup, and target rebuild failures are fatal. Failed in-place config changes keep the previous live config.
- Permission hiding/restoration failures are warning-level unless a direct node restriction call returns an error to the caller.

### Combo System (v0.0.10)
- **Modifier key combinations**: hold DSE button + press standard key → mapped output
- Format: `[modifier] remap="combo"` + `[[modifier.combos]]` entries
- L1: detection reads post-turbo snapshot (isolation prevents cross-rule pollution), suppression clears modifier+key from state
- L2: injection contributes combo outputs in parallel with remap (both read L1, no cross-talk)
- Turbo+combo allowed: turbo toggle visible to combo detection, output follows turbo phase
- Config validation: remap/combo mutual exclusion, key/output validation, duplicate key reject, self-key reject, FN+face reject, touchpad partition reject
- Combo output can point to macro name (`Target::Macro`) for direct macro activation
- **Known limitation**: d-pad (hat switch) cannot encode 3+ simultaneous directions; conflicting dpad outputs collapse to center per HID spec

### Macro System (v0.0.11)
- **Timed key sequences**: press trigger button → macro plays back step sequence with per-step press_ms/release_ms timing
- Format: `[button] remap="macro_name"` + `[macros.macro_name]` with `sequence = [...]` and optional `mode`
- Two modes: `hold` (hold-to-loop, release-to-stop) and `single` (one-shot, keeps running after release)
- L2: macro detection reads L1 (Physical source) or combo injection (Combo source via `Target::Macro`)
- L2: active macro steps contribute their current gamepad/keyboard ownership to the shared `OutputIntent`; timer deadlines advance steps even when no physical report arrives
- Config validation: empty sequence reject, release_ms > press_ms, macro name vs button name conflict, same-key turbo+macro mutual exclusion
- Runtime config apply: macro runtimes rebuilt after an acknowledged `switch-config`

### Keyboard Target (v0.8.0)
- **Keyboard output via uinput**: `remap = "key:<keyname>"` creates keystrokes on a virtual keyboard
- Config format: `key:<name>` as remap target, combo output, or macro step key (e.g. `"key:space"`)
- 107 keycodes supported: letters, numbers, F-keys, navigation, modifiers, symbols, numpad, media
- **uinput device** (`edgemap Keyboard`): auto-created on daemon start, falls back to dummy if unavailable
- **Pipeline integration**:
  - L2 Remap: source button contributes a desired keyboard owner
  - L2 Combo: combo output contributes the same owner type
  - L2 Macro: `StepTarget::Keyboard` contributes while its timed step is pressed
  - L2 Keyboard sync: unions all owners, then presses/releases only the difference from successfully held keys
- Turbo + keyboard: turbo toggles source button through L2 remap → keyboard event (no dst needed)
- Split touchpad → keyboard: `[touchpad_left] remap = "key:left"` supported
- GUI: `Keyboard...` entry in remap/combo/macro drop-downs → KeyboardPicker with search filter and 9 categories
- Manual input: typing `key:space` directly in editable comboboxes works, validated at TOML save time

### Device Detection
- Enumerate initialized hidraw devices through libudev and monitor add/remove events without polling
- Use `HIDIOCGRAWINFO` to match VID/PID only after libudev identifies an initialized hidraw candidate
- Physical-only: reject UHID virtual devices (check `/sys/class/hidraw/N/device/uevent`)
- USB and Bluetooth source hidraw are accepted for DualSense and DualSense Edge
- Both DualSense (0x0CE6) and DualSense Edge (0x0DF2) supported
- HID report descriptor read from physical device via HIDIOCGRDESC; read failure aborts device open
- USB state validation reads the first full input report on open. BT skips open-time validation because BT may first deliver a minimal 0x01 report; runtime `SourceCodec` validation handles full 0x31 reports and CRC.
- `output_device = "dualsense"` overrides the virtual device to regular DS (PID 0x0CE6 + `DS_USB_DESCRIPTOR`); applying a changed target recreates UHID from retained config content
- `output_device = "dualshock4"` exposes a DualShock 4 target (PID 0x09CC + `DS4_USB_DESCRIPTOR`, Beta); native DS4 games under Proton should use the DS4 UHID MI_03 identity patch from `proton-eg-patch` for best compatibility
- Multi-device: warn if more than one DualSense detected
- Disconnect cooldown: 2-second sleep after hidraw `EIO` / `ENODEV` / `ENXIO`

### Rust Tests (309 default-suite tests, 4 additional environment-dependent tests)

| Target | Tests | Coverage |
|--------|-------|----------|
| library | 105 | capabilities, typed config validation/compilation, ownership-aware mapping, bounded loading, control protocol/limits, PCM packets, daemon locks, keycodes, and signalfd shutdown |
| `dseuhid` | 146 | codecs, USB and Bluetooth output scheduling, Bluetooth audio, device discovery, keyboard chord ordering, source/timer transforms, session lifecycle, and UHID reports |
| `edgemap` | 40 + 4 environment-dependent | XDG paths, profile selection, acknowledged config changes, inotify handling, audio capture recovery, audio filtering/encoding, and PipeWire capture |
| CLI integration | 18 | help/error streams, ambiguous input rejection, exit behavior, create/validate output, and capabilities TOML |

### GUI Tests (45 total, PyQt6 offscreen)

Coverage includes capability-contract parsing, private-package launcher resolution and Python-version rejection, atomic file/directory fsync ordering, profile schema errors, save/cancel results, macro initialization and reference integrity, TOML quoting, arbitrary profile paths, XDG/HOME handling, passthrough/split serialization, output device and forced audio haptics serialization, DS4 selection warning behavior, keyboard picker state, action-button styling, and Rust validator compatibility.

### Tools
| Tool | Binary | Description |
|------|--------|-------------|
| `dseuhid` | main | UHID proxy daemon (`-c`/`--config-path`, `version`, `help` subcommands) |
| `edgemap` | `src/bin/edgemap/` | User-side CLI: capabilities, validate, create-config, switch-config (no root). Daemon mode (d/daemon): auto-create config, profile auto-switch, inotify config reload, seqpacket state subscription, notify-send |
| `edgemap-gui` | `gui/edgemap_gui/` | Privately installed PyQt6 package with a prefix-aware launcher: Rust-provided capabilities, XDG-aware paths, remap/turbo/combo/macro editing, macro reference management, and safe TOML serialization |
| `completions/` | zsh | zsh completions for `dseuhid` and `edgemap` commands (validate/switch-config auto-complete configs from `~/.config/edgemap/`) |

## Bugfixes (chronological)

See [BUGFIX.md](./BUGFIX.md) for the complete list.

## Future Plans

### Planned — Next Features

| Priority | Feature | Complexity | Description |
|----------|---------|-----------|-------------|
| Low | **Trigger source mapping** | Medium | Analog threshold events (half-press vs full-press) |

### Explicitly Abandoned

| Feature | Reason |
|---------|--------|
| D-Bus interface (zbus) | The versioned local seqpacket protocol provides acknowledged commands and state subscription without an async runtime |
| Direct dseuhid config-file watch | edgemap owns config selection and sends bounded config content through transactional `switch-config` requests |
| Multiple controllers | Not planned. |
