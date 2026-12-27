# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.21] — 2026-12-27

### Added

- **WebInspector `AutomationSession` browsing-context/window management** (`ios-core`):
  - Added `BrowsingContextPresentation` (`Window` / `Tab`) re-exported from `ios_core::webinspector` / `ios_core::services::webinspector` with WebKit wire serialization.
  - Added `AutomationSession::window_handles`, `create_window(Option<BrowsingContextPresentation>)`, `switch_to_window`, `switch_to_browsing_context_frame`, `switch_to_top_level_browsing_context`, `top_level_handle`, `set_page_load_timeout`, and public `AutomationSession::send_command_and_wait`, keeping `top_level_handle` unchanged until `switch_to_window` succeeds and rejecting missing or empty handles / missing `contexts` arrays with `WebInspectorError::Protocol`.

### Fixed

- **Automation deadline alignment, overflow safety, WebDriver timeout cap, and Rust 1.101 clippy** (`ios-core`, `ios-cli`):
  - Aligned `AutomationSession` navigation (`wait_for_navigation_to_complete`, `navigate`, `go_back`, `go_forward`, `refresh`) and implicit-wait `evaluate_js_function` local client deadlines with their wire `pageLoadTimeout` / `callbackTimeout` values (preserving the legacy 10-second wait for zero timeout), added 2 seconds of saturating local IPC headroom so Safari wire timeouts return without invalidating the client, and capped local deadlines at 30 years so `Duration::MAX` and WebKit's `(1 << 53) - 1` ms sentinel do not overflow `Instant::checked_add` on macOS/FreeBSD.
  - Bounded `ios webinspector selenium` `AutomationSession` page-load timeout to `server.timeout` (`--timeout`, default 20s) before clearing the client operation timeout in `build_selenium_runtime`.
  - Resolved Rust 1.101.0 clippy lints (`clippy::unnecessary_box_pin` and `clippy::unnecessary_lazy_evaluations`) in `ios-cli` (`companion.rs`, `notification.rs`, `tunnel/reconnect.rs`, and control tests).

## [0.1.20] — 2026-12-21

### Added

- **Foldable multi-display, Indigo HID, and viewer rotation/audio** (`ios-core`, `ios-cli`):
  - Added `coredevice::build_stream_request_with_action` / `stream_invoke_with_action` and `deviceinfo` display/standby/motion/hinge-angle/spatial-orientation streams plus `ios info auth-identifiers`, `standby`, `motion`, `display --stream`, and `ios screenshot --display-unique-id`.
  - Added Indigo digitizer (`tap`, `swipe`, `edge-swipe`, `pinch`), `NamedButton` (`Action`, `CameraControl`), `MuteSwitchState`, Apple Virtualization binary KV encoder (`HingePreset`, `FoldableOrientation`, `DisplayPanelState`), `UniversalHidServiceClient` multi-drag/unstick, `ios_core::orientation`, `ios hid` subcommands, and `ios device-control orientation`.
  - Added viewer `--display-id`, active-display polling, frame crop/rotation and inverse coordinate mapping, touchscreen `_ServiceID` rebinding, RTCP PLI helper, and `--audio` paired AAC-ELD fMP4 -> `ffmpeg` -> s16le PCM streaming (`GET /audio.bin`).
- **WebInspector CDP compatibility & REPL** (`ios-core`, `ios-cli`):
  - Added `cdp_repl` lexical console expression rewriter, `cdp_debugger` script/breakpoint adapter, non-blocking target attach, expanded `Page`/`Runtime`/`Network`/`Storage` CDP compatibility, `wda` compatibility updates, `--no-rewrite` / `--no-console-rewrite` CLI flags (`eval`, `js-shell`, `cdp`), and `PageCdpAdapter` / `JsContextCdpAdapter` integration for `replMode: true` (including top-level `await` settlement) and `DebuggerAdapter`.
- **Wireless pairing, direct host connect, and global CLI overrides** (`ios-core`, `ios-cli`):
  - Added `RemoteConnectConfig`, `connect_remote_pairing_host`, `connect_mobdev2_host`, `ConnectedDevice::connect_direct_rsd` (with native `TunnelEndpoint::DirectIpv4` support), global `--mobdev2`/`--mobdev2-host`/`--remotepairing`/`--remotepairing-host`/`--rsd` flags, and `ios tunnel start --reconnect`.
  - Added `SrpSession::with_pin`, `_remotepairing-manual-pairing._tcp.local.` discovery and `RPPairing` PIN pairing on `ios pair wifi`, `ios lockdown pair` / `pair-wireless` (`PairCU`), and USB-preferred/ambiguity-safe default selection in `ios forward`.
- **XCTest filtering, WatchKill, DDI hints, and sandbox syslog** (`ios-core`, `ios-cli`):
  - Added `select_test_configurations` with `--only-test-configuration` / `--skip-test-configuration` on `ios runtest`.
  - Added `SharedDtxConnection::subscribe_channel_zero`, `SharedNotificationClient` (`memoryLevelNotification:` + `disable()`), and `ios apps kill --watch --bundle-id`.
  - Added `imagemounter::ddi_services` missing-DDI warning hints (preserving `XpcError::ServiceNotFound`), `accessibility-audit list-items` locked-screen focus-timeout hints, and `ios syslog sandbox` syscall ID resolution.
- **Live callstacks, pure-Rust symbolicator, and IPS v2 parsing** (`ios-core`, `ios-cli`):
  - Added `CoreProfileConfig::time_profiler`, `instruments::stackshot` kcdata/`RAW_VERSION2`/`RAW_VERSION3` parser, and `ios instruments callstacks-live` (including `-n/--count` and bounded stop cleanup).
  - Added pure-Rust `fetchsymbols::symbolicator` (64-bit Mach-O, `dyld_shared_cache`, HTTP `POST /symbolicate` client) and `ios symbols download` default cache directory with size-match skipping and `--force`.
  - Added IPS JSON v2 stackshot (`bug_type 288`), kernel panic (`210`), and JSON/text spindump & resource report (`bug_type 90`, `145` diskwrites, `202` CPU) parsing in `crashreport` and `ios crash view` / `parse`, passing extracted OS build versions to remote symbolication.
- **AP TSS, firmware discovery, encrypted backup inspection, and AFC WebDAV** (`ios-core`, `ios-cli`):
  - Added `build_ap_tss_request` / `send_tss_request`, `ios restore tss`, `IpswPreflight::open_with_variant` / `--variant`, and `ios restore list-firmwares [--beta]`.
  - Added `--password` (`IOS_BACKUP_PASSWORD`) decryption into owner-only RAII temp directories for `ios backup info` / `list` and stale `/iTunesRestore/RestoreApplications.plist` cleanup on `--skip-apps`.
  - Added `AfcClient::walk` / `dirlist`, `ios file tree --depth`, recursive `ios file pull [--ignore-errors]`, and `axum`-backed `ios file webdav` guarded by `ServerAccessArgs` / `HttpBoundary`.

### Fixed

- **DDI/Cryptex, transport, viewer, WebInspector, backup/restore, and Instruments stability** (`ios-core`, `ios-cli`):
  - Updated DDI Cryptex default build ID to `27C47` (`26.4+`, immutable tag `ddi-27C47`), added Windows WinINET system proxy resolution for downloads, `copy_devices()` mount fallback, auto-replace for installed-but-unmounted Cryptex, strict `(board_id, chip_id)` matching, `--replace`, and SHA-384 remount checks.
  - Scoped macOS `remoted` handshake UUIDs, added `FIRST_REPLY_TIMEOUT`, HTTP/2 `PING` ACK, per-`(udid, host)` heartbeat singleflight with 15s `Marco` timeout, Pair-Setup TLV `TYPE_ERROR`, narrowed `tunnel serve` federation skip to connect/timeout errors, disconnect exit on `tunnel start`, and `ConnectedDevice` tunnel keepalive plus RSD feature checks in `DeviceInfoClient` / `ios info` / `ios mobilegestalt`.
  - Added userspace IPv6 UDP forwarding and RFC 8200 checksummed outbound RTCP egress in `UserspaceTunDevice` / `TunnelHandle` / `MediaStreamSession`, allowing `ios viewer --hevc` and Universal HID to fall back to userspace tunnels without interrupting active display streams.
  - Fixed viewer `--hevc` idle keepalive, upfront iOS 27 `displayservice` check, `/status` + offline overlay, Windows WinGet FFmpeg auto-discovery, iOS 17–26 CoreDevice-to-DTX screenshot fallback latching and fast-fail, Indigo close grace period and button hold durations, WebInspector trailing blank frame gating (real TLS only), 64 MiB CDP cap with `devtools://devtools` origin support, bounded WebInspector startup handshake retry for iOS 18+/27.x cooldown gates (`webinspector::handshake`), and top-level `await` Promise settlement via `Runtime.awaitPromise`.
  - Fixed CoreDevice `AppService` nested iOS 27 `ProcessTermination` parsing (Swift enum signals, `exitContext`, `status.terminatingSignal`) with `raw` JSON output preservation and raised ZipConduit ZIP32 `MAX_ENTRIES` ceiling to `65534`.
  - Fixed Backup2 `Last Backup Date` / incremental `Info.plist` preservation / atomic write / `MB_ERROR_INVALID_BACKUP`, Restore `RESTORE_BOOT_ARGS` / `restored` error handling, CoreProfileSession `"ur"` serialization / `kdebug` header skipping / `Ctrl-C` stop, `callstacks-live` stdout flushing per sample, PCAP per-packet flush / `Ctrl-C`, and AFC/crashreport unreadable-child handling.

## [0.1.19] — 2026-12-02

### Added

- **Multiplexed DTX connection & shared Instruments clients** (`ios-core`):
  - Added `SharedDtxConnection` and `DtxChannelHandle` to multiplex concurrent RPCs and per-channel streaming queues over a single DTX transport with isolated backpressure, automatic channel-0 capability/cancel handling, and clean teardown.
  - Added shared Instruments clients (`SharedDeviceInfoClient`, `SharedSysmontapService`, `SharedGraphicsMonitorClient`, `SharedNetworkMonitorClient`, `SharedScreenshotClient`, `take_screenshot_dtx_shared`, and `SharedCoreProfileSessionClient`).
- **Concurrency-bounded usbmuxd TCP port prober** (`ios-core`):
  - Added `probe_listening_ports`, `probe_listening_ports_with_concurrency`, `probe_listening_ports_at`, `MuxClient::probe_listening_ports*`, and `ConnectedDevice::probe_listening_ports` with per-port timeouts and USB-preferred device selection.
- **Lightweight FPS preset & frame-time smoothness metrics** (`ios-core`, `ios-cli`):
  - Added `CoreProfileConfig::lightweight_fps()` filtering strictly to frame-commit kdebug codes without callstack capture overhead.
  - Added `FpsSample::frame_times_ms`, `FpsSample::smooth`, and `calculate_smooth` (population standard deviation of per-frame intervals), included in `ios instruments fps` JSON output.
- **System-level `sysmontap` memory & `DeviceInfoClient::mach_time_info`** (`ios-core`):
  - Added `ProcessSample::system`, `ProcessSample::system_memory`, `SysmontapService::next_mem_sample`, and `SysmontapService::next_snapshot` with VM page-count scaling for `physMemSize` on newer iOS versions, plus `DeviceInfoClient::mach_time_info`.
- **Configurable `NetworkMonitorConfig::replay_last_recorded_session`** (`ios-core`):
  - Added `NetworkMonitorConfig` and `connect_with_config` / `start_with_config` on `NetworkMonitorClient` and `SharedNetworkMonitorClient`, tolerating peer `NSError` replies on iOS 27+ when `replayLastRecordedSession` is unsupported.

### Fixed

- **Battery current `Amperage` fallback** (`ios-core`, `ios-cli`):
  - Added `BatteryDiagnostics::amperage` and `BatteryDiagnostics::effective_amperage()`, falling back to top-level or `BatteryData` `Amperage` when `InstantAmperage` is omitted.
- **Standalone `sysmontap` system frames & `NetworkMonitor` `NSNull` fields** (`ios-core`, `ios-cli`):
  - Yielded standalone `SystemCPUUsage` and `System` frames from `next_process_snapshot` instead of dropping frames without a `Processes` dictionary, while skipping empty process snapshots in `ios instruments sysmon-process` and `sysmon-threshold`.
  - Updated `NetworkMonitorClient` `ConnectionUpdate` parsing to accept 4-element directional updates and treat `NSNull` counters/RTT fields as `0`.

## [0.1.18] — 2026-12-01

### Fixed

- **Newer iOS `diagnostics_relay` battery capacity & temperature fallback** (`ios-core`, `ios-cli`):
  - Updated `diagnostics::query_battery` and `DiagnosticsClient::query_battery` to backfill missing capacity and electrical counters (`InstantAmperage`, `Temperature`, `Voltage`, `CurrentCapacity`, `DesignCapacity`, `NominalChargeCapacity`, `AbsoluteCapacity`, `AppleRawCurrentCapacity`, `AppleRawMaxCapacity`, `CycleCount`) from `IOPMPowerSource.BatteryData` on newer iOS versions.
  - Added optional `AppleSmartBatteryPack` IORegistry fallback (`AppleSmartBatteryPack.BatteryData.Temperature` / `Temperature`) when `IOPMPowerSource` omits battery temperature, while bounding `DiagnosticsClient::query_battery` under a single operation deadline.
- **CI compatibility with Rust 1.100 Clippy** (`ios-core`):
  - Replaced range-indexed `script.frames` loops in `session::device` tests with `.iter().enumerate().take(...)` to satisfy `clippy::needless_range_loop` under `-D warnings`.

## [0.1.17] — 2026-11-09

### Fixed

- **Legacy iOS < 17 Lockdown `debugserver` & `ios debug` support** (`ios-core`, `ios-cli`):
  - Lowered the `com.apple.debugserver.DVTSecureSocketProxy` service selection threshold from iOS 15 to iOS 14 (`version.major >= 14`).
  - Exposed `ConnectedDevice::pair_record` and `ConnectedDevice::connect_lockdown_port`, and added `connect_debugserver_with_device` to reuse a single connected device handle.
  - Wired legacy Lockdown `debugserver` proxying into `ios debug` for iOS < 17 devices with 30-second timeouts and Ctrl-C cancellation across version probing, installed-app lookup, and handshake.
  - Added `LockdownTlsDebugStream` to treat missing TLS `close_notify` (`UnexpectedEof`) from `DVTSecureSocketProxy` after local client write shutdown (`poll_shutdown`) as clean EOF while still surfacing mid-session disconnects.
- **iOS 27.2 RemoteXPC streaming (`streamapplist`) timeout** (`ios-core`):
  - Updated `XpcOperation::recv` to drain pending messages on both `STREAM_SERVER_CLIENT` (stream 3) and `STREAM_CLIENT_SERVER` (stream 1) before awaiting `recv_any_stream_inner()`, fixing 30-second timeouts in `ios apps list --coredevice` on iOS 27.2 where `dtappserviced` delivers `pushing.elements` and `finishStreaming` frames on `stream=1`.
- **CLI capability gating, argument validation ordering, and `unsupported` error classification** (`ios-cli`):
  - Added structured `CoreDeviceRequiresIos17` and `UnsupportedCliDecision` error types in `output.rs` so single-pass error chain inspection preserves the `unsupported` error class and primary diagnostic across `.context(...)` and `std::io::Error` wrappers.
  - Validated `--coredevice` file arguments (`validate_coredevice_file_args`) before probing device `ProductVersion` in `ios file`.
  - Added an iOS 17+ version gate (`ensure_cryptex_supported`) to `ios ddi cryptex`, marked `ios apps list --coredevice` on iOS < 17 with `unsupported_cli_decision`, and allowed `LockdownError::Protocol` containing `"InvalidService"` to trigger DTX screenshot fallback in `ios screenshot`.

## [0.1.16] — 2026-11-08

### Added

#### iOS 26 / 27 / 27.2 Protocol Adaptations & CoreDevice Tunnel
- Added a **20ms ICMPv6 Echo Request Nudge** in the userspace `smoltcp` tunnel
  stack (`CDTunnel`) when active TCP sockets await device responses, eliminating
  multi-second packet stalls during high-frequency HTTP/2 RemoteXPC and DTX
  bursts on iOS 18–27.2.
- Added **IPv6 UDP datagram forwarding** in the Userspace Tunnel proxy alongside
  TCP stream proxying, enabling unprivileged `dtremotedisplayd` RTP media
  streaming and HID touch authorization on Windows, macOS, and Linux without
  Administrator/root privileges.
- Added iOS 26/27 `com.apple.coredevice.feature.configuredevice` configuration
  actions (`liquid-glass-opacity` and `increase-contrast`) under
  `ios device-control configuration`, and included `LiquidGlass` in the default
  supervised setup skip list.
- Added CoreProfileSession Stackshot (`com.apple.instruments.server.services.coreprofilesessiontap`)
  `sharedCache` UUID extraction in `ios symbols list` for iOS 17–27+ devices that
  omit `com.apple.dt.fetchsymbols` from `DTServiceHub`.
- Added automatic 100ms TCP FIN drain before tearing down ephemeral Userspace
  Tunnels in `ios file --coredevice` so `dtfileserviced` cleanly releases
  sessions across consecutive invocations.

#### Screen & Media Streaming (`DisplayService` & `Viewer` — F04)
- Added real-time **H.265 (HEVC)** video and **AAC** audio RTP access-unit
  streaming (`ios device-control display status | video | audio`) via
  `com.apple.coredevice.diagnosticsservice` (`dtremotedisplayd`) over both
  Kernel TUN and unprivileged Userspace Tunnel (`UAFH` UDP framing, `CUID`,
  `VRAT` dictionary negotiation, device-issued stream-token stopping, and
  `DisplayError::MediaInUse` for camera/microphone conflicts).
- Added interactive Web viewer (`ios viewer web`) and RFB 3.8 VNC server
  (`ios viewer vnc`) with MJPEG/PNG frame streaming, persistent timestamped
  HEVC decoding via external FFmpeg, **16-bit Display P3 PNG screenshot**
  expansion (`png::Transformations::EXPAND | STRIP_16`) for Pro Max displays,
  interactive touch/key/button/orientation controls, and bidirectional clipboard
  sync (`--share-clipboard`).

#### Universal HID (`ios hid`)
- Added `ios hid` subcommands for `tap`, `swipe`, `button`, phased `touch`,
  **5-finger `multitouch`** (`--points` with independent `TouchIdentifier`
  finger slots), `text`, and `key`.
- Added automatic **500ms touch authorization settle** after `dtremotedisplayd`
  RTP session startup, **300ms virtual keyboard settle** before typing, and
  **Shift modifier lead-in/lead-out** (25ms lead-in/hold/release) for uppercase
  letters and shifted ASCII symbols on iOS 18–27.2.

#### WebInspector, CDP & W3C WebDriver (F02)
- Added `ios webinspector` subcommands (`opened-tabs`, `eval`, `launch`,
  `js-shell`, `cdp`, `webdriver`) with separated wire/model/client/session
  ownership and bounded application/page caches.
- Added Chrome DevTools Protocol (`cdp`) bridge compatible with `puppeteer-core`
  and `playwright-core` (`connectOverCDP`), supporting `Runtime`, `Page`
  (navigation, lifecycle events, frame tree, screenshots), `Network`, `Fetch`
  (interception/fulfill/continue), `Input` (`dispatchMouseEvent`,
  `dispatchTouchEvent`, `dispatchKeyEvent`, `insertText`), `Performance`, and
  `HeapProfiler` (`takeHeapSnapshot` via `Heap.gc` + `Heap.snapshot`). See
  [CDP client workflow](docs/cdp-client-workflow.md).
- Added W3C WebDriver (`webdriver`) HTTP server compatible with
  `selenium-webdriver` (session lifecycle, navigation, script execution,
  screenshots, element location, click, and text entry).

#### File Management (`AFC` Extended Opcodes & CoreDevice `FileService`)
- Added complete Apple File Conduit (AFC) extended opcodes to `ios-core::afc`
  and `ios file`: `GetConnectionInfo` (`connection-info`), `GetFileHash` and
  `GetFileHashWithRange` (`hash --offset --length`), `FileRefReadWithOffset` and
  `FileRefTell` (`pread`), `FileRefWriteWithOffset` (`pwrite`), `TruncateFile`
  and `FileRefSetFileSize` (`truncate [--by-fd]`), `SetFileTime` (`set-time`),
  and `GetSizeOfPathContents` (`dir-size`).
- Added full CoreDevice `fileservice` (`ios file --coredevice` `ls`, `mkdir`,
  `push`, `pull`, `mv`, `rm --recursive`) across `temporary`,
  `app-data-container`, `app-group-data-container`, `root-staging`, and
  `system-crash-logs` domains.

#### Developer Diagnostics, Pasteboard, XCTest & Restore/SDK (F03, F05, F06)
- Added Darwin-notification pasteboard monitoring (`ios pasteboard watch`) with
  fresh PULL connections, baseline suppression, and `(nonce, changeCount)`
  deduplication alongside `pasteboard get` and `pasteboard set` (text, URL, and
  binary UTI payloads).
- Added automatic iOS 17+ RSD `com.apple.internal.dt.remote.debugproxy` fallback
  in `ios debugserver` (`send`, `proxy`) and `ios debug` when Lockdown
  `com.apple.debugserver` is unavailable on iOS 17–27+.
- Added reusable `TestWorkflowEngine` (`runtest`, `runxctest`) with `.xctestrun`
  v1/v2 parsing, bounded package installation, JUnit/JSON result sidecars, and
  `runwda --once`.
- Added restored plist transport, IPSW OS image inspection/extraction, and
  bounded ASR data-port serving (`ios restore`).
- Added finite existing-trust `DeviceSession` (`IosDeviceSession` in C FFI,
  `ios_rs.DeviceSession` in Python) for bounded device queries (`ProductType`,
  `ProductVersion`, `DeviceName`), application listing, AFC file reads, and
  syslog streaming with explicit cancellation and resource budgets. See
  [owned device query contract](docs/owned-device-query.md).
- Added `ios tunnel auth create|check` and scoped access policies for `tunnel serve`,
  `webinspector cdp`, and `webinspector webdriver`, plus `--error-format=json`
  for structured machine-readable CLI failure envelopes. See
  [error contract](docs/error-contract.md) and
  [manager route intent](docs/manager-route-intent.md).
- Streamed bounded ZIP32 IPA installs from admitted directory metadata and 64 KiB
  decode buffers, preserving CRC checks and deadlines.
- Extended explicit-target `ios doctor` reports with read-only personalization
  manifest, DDI component, pairing-directory, and RSD route observations.

### Fixed

- Hardened lifecycle, cancellation, and deadline boundaries across Lockdown,
  RSD, HTTP/2 RemoteXPC, DTX, AFC, MobileBackup2, DeviceLink, NotificationProxy,
  Companion, SpringBoard (`--request-timeout-ms`), FPS capture, and WebInspector
  sessions. See [lifecycle contract](docs/lifecycle-contract.md).
- Propagated CLI stdout write/newline/flush failures through a shared fallible
  boundary so closed result pipes return exit 1 instead of panicking. See
  [plist/JSON contract](docs/plist-json-contract.md) and
  [backup contract](docs/backup-contract.md).
- Preserved existing file-pull and backup output until staged transfers succeed,
  refused symlink destinations with `--force`, and cleaned temporary files on
  cancellation.
- Restricted CLI logging to reviewed project targets and redacted credentials,
  pair records, and raw device payloads from `Debug` and automatic error
  diagnostics.
- Opened a fresh RemoteXPC connection for each subsequent Display request,
  omitted `VRAE:0` from video negotiation so the device can adapt its encoder,
  and stopped display capture or accessibility visuals cleanly on Ctrl-C.

## [0.1.15] — 2026-09-07

### Added

- Added kernel tunnel support to the Python and C FFI bindings alongside the
  existing userspace tunnel backend.
- Added deterministic coverage for XPC/RSD initialization deadlines,
  cancellation recovery, fallback handshakes, and release artifact gates.

### Changed

- Bounded HTTP/2, RemoteXPC, and RSD proxy initialization with shared
  deadlines, dropping partial sessions before fallback attempts.
- Made interrupted RemoteXPC writes, reads, stream opens, and window updates
  preserve framing state safely and reject poisoned connections.
- Added `ios --version` output and expanded release CI artifact smoke checks.

## [0.1.14] — 2026-09-04

### Added

- Added bounded RemoteXPC file-transfer side-channel handling and remote
  symbol listing/download support for current iOS releases.

### Fixed

- Preserved unsigned sysmontap and DTX integer values instead of narrowing
  device-provided 64-bit attributes.
- Aligned filtered Backup2 status codes and modification-date encoding with
  the iOS 15 DeviceLink wire format.
- Hardened iOS 26 symbol side-channel and OS trace archive handling, including
  bounded stream state and complete archive validation.
- Kept the workspace checks compatible with the documented Rust 1.80 MSRV.

## [0.1.13] — 2026-08-30

### Fixed

- Made backup integration expectations compare canonical layout paths, so
  macOS's `/var` alias does not turn a successful backup into a false failure.

## [0.1.12] — 2026-08-30

### Fixed

- Validated the directory target after accepting macOS's exact root-owned
  temporary-directory aliases, so OS-trace output works through `/var` and
  `/tmp` without weakening user-symlink rejection.

## [0.1.11] — 2026-08-30

### Fixed

- Accepted macOS's root-owned `/var`, `/tmp`, and `/etc` aliases into
  `/private` while continuing to reject user-controlled symlink components.
- Made backup and OS-trace path fixtures use the same canonical spelling as
  production so macOS system aliases and Windows short/long path forms do not
  cause false failures or premature mock-stream EOFs.

## [0.1.10] — 2026-08-30

### Added

- Added legacy MobileBackup2 backup helpers, crash-report workflows, and
  read-only InstallCoordination install-record queries.
- Added CoreDevice app, file, diagnostics, media, pasteboard, companion, HID,
  configuration, orientation, XCTest, WebInspector, and trace workflows.
- Added matching Rust, C FFI, Python, CLI, protocol, and feature documentation
  for the expanded service surface.

### Changed

- Extended tunnel and RemoteXPC service handling for CoreDevice paths while
  keeping service-dependent behavior explicit when a device omits an endpoint.
- Added bounded deadlines, transfers, streams, and device-input parsing across
  the new service clients, with atomic host-file output where applicable.
- Documented Git Bash/MSYS device-path conversion and the RSD default filter,
  full-directory, prefix, and feature-metadata contracts.

### Fixed

- Hardened AFC framing/status validation, file replacement and Windows long-path
  handling, XPC/HTTP2 response routing, cancellation, and cleanup paths.
- Corrected activation diagnostics to redact daemon-supplied payloads and fixed
  backup manifest persistence and InstallCoordination request/response handling.

## [0.1.9] — 2026-08-29

### Added

- Exposed RSD-advertised service feature identifiers through `ios-core`, the
  `ios rsd services --features` command, the C FFI, and Python tunnel objects.
- Added detailed MobileBackup2 free-space diagnostics after device purge
  requests.
- Added `ServiceDescriptor::features`, `ServiceDescriptor::new`, and RSD
  capability helpers for Rust consumers.
- Added `ios_tunnel_rsd_services_json` to the C ABI and `service_ports` plus
  `service_features` to the Python `Tunnel` object.

### Changed

- Reduced MobileBackup2 host-to-device transfer frames to 32 KiB and streamed
  device-to-host payloads through bounded buffers.
- Decoded BSD `vis(3)` escapes in syslog relay messages and made process filters
  recognize Apple's `Process(Library)` annotation.
- Preserved the existing JSON schema for `ios rsd services` and `rsd check` by
  keeping feature metadata opt-in. Passing `--features` adds `features` to
  JSON and human-readable output; without it, services JSON remains
  `name`/`port` and check JSON remains unchanged.
- TCP dials and initial tunnel/RSD/XPC setup paths now fail after 15 seconds
  instead of inheriting the host operating system's long retry window.

### Fixed

- Bounded tunnel TCP connection attempts, InstallationProxy Browse responses,
  and pending DTX state so stale or malformed device traffic cannot stall or
  grow memory indefinitely.
- Rejected invalid RSD ports and malformed DTX length/fragment metadata instead
  of truncating values or accepting incomplete frames.
- Accepted additional NSKeyedArchiver UID indirections and nullable XCTest
  fields, and encoded object-valued XCTest configuration fields as keyed
  references.
- InstallationProxy Browse now enforces separate response-chunk and app-entry
  limits before retaining more device data.
- MobileBackup2 file transfers use bounded buffers and 32 KiB host-to-device
  frames; insufficient-space failures include the available-space diagnostics
  collected around purge requests.

## [0.1.8] — 2026-07-27

### Added

- Added Bluetooth HCI capture through `ios btlogger`, CoreDevice feature groups, and remote symbol download support.

### Changed

- Refactored tunnel, RemoteXPC, and device connection orchestration for direct and userspace-proxy transports.
- Added explicit overwrite and destructive-operation guards across the CLI.
- Bumped workspace crates and internal `ios-core` dependency versions to `0.1.8`.

### Security

- Restricted persisted private-key material to the owner on Unix and zeroized pairing secrets where supported.
- Bounded device-controlled allocations and parser recursion across XPC, DTX, OPACK, NSKeyedArchiver, AFC, fileservice, SpringBoard, and syslog paths.

### Fixed

- Fixed XPC HTTP/2 receive-window replenishment and cancellation-safe tunnel packet reads.
- Corrected personalized DDI selection and download validation.
- Fixed protocol decoding, device discovery, file/path handling, and CLI/service correctness issues.

## [0.1.4] — 2026-04-27

### Changed

- Bumped workspace version to `0.1.4`.
- Code review P0/P1/P2 fixes: allocation guards, FFI safety, async FS, module visibility, dead features, test coverage, shared test utilities, service error macro, house_arrest module structure.

## [0.1.2] — 2026-04-27

### Added

- PyPI package now includes a user-facing README with install instructions, API reference, and usage examples.
- CI validates that the git tag version matches the workspace `Cargo.toml` version before publishing.

### Changed

- Bumped workspace version to `0.1.2`.

### Fixed

- Fixed empty PyPI documentation by adding the `readme` field to `pyproject.toml`.
- Corrected stale crate count and name references in CHANGELOG v0.1.0 infrastructure section.

## [0.1.1] — 2026-04-24

### Added

- Added crate-level README files for every workspace crate so crates.io package pages have documentation.
- Added a reusable crates.io publish script with retry/backoff handling for crates.io rate limits.
- Public README, contribution guide, security policy, and user/developer documentation.
- GitHub issue templates and pull request template.

### Changed

- Bumped workspace crates and internal crate dependency versions to `0.1.1` for a documentation refresh release.
- Updated the tag release workflow to use the shared publish script instead of fixed 30-second sleeps.
- Removed local machine-specific Cargo/PyO3 configuration from the repository.
- Normalized example/test placeholder names and temporary paths for public release.

## [0.1.0] — 2026-04-21

### Added

#### Device Management
- USB and network device discovery via usbmuxd
- Lockdown protocol with TLS session, pair record, and supervised P12 pairing
- WiFi pairing CLI for network-only setups
- iOS 17+ CDTunnel handshake with kernel/userspace TUN forwarding
- XPC/RemoteXPC service discovery (RSD) over HTTP/2
- mDNS/Bonjour device discovery CLI

#### App Management
- App install/uninstall/launch/kill via InstallationProxy
- Streaming Zip Conduit fast install (Xcode-style)
- iOS 17+ CoreDevice appservice support
- Process signal sending (arbitrary signals) and pkill by name

#### File System
- Apple File Conduit (AFC) — ls, pull, push, mkdir, rm
- iOS 17+ XPC file service

#### Instruments & Performance
- CPU/GPU/FPS/network/energy monitoring via sysmontap
- Per-process monitoring with CPU threshold alerts
- Core Profile Session (FPS frame timing)
- KDebug trace event CLI
- HAR (HTTP Archive) logging

#### Screen & UI
- Screenshot capture (single and MJPEG stream)
- SpringBoard icon layout get/set, wallpaper export, orientation
- Accessibility audit and interactive element navigation

#### Diagnostics
- Real-time syslog streaming
- Crash report download and management
- OS trace relay process listing
- Network packet capture (pcapd)
- Developer disk image auto-download and mount

#### Device Configuration
- Configuration profile install/remove (MCInstall)
- Provisioning profile management (misagent)
- Location simulation (coordinate set/reset/GPX playback)
- Device state induction (enable/disable thermal, network conditions)
- Notification subscribe/post
- Backup create/restore

#### Security & Debug
- AMFI developer mode management
- LLDB debugserver connection
- XCTest execution framework (testmanager)
- WebInspector protocol for Safari/WebView debugging

#### Infrastructure
- Workspace with 4 crates, unified dependency management
- Feature-gated service modules (30+ features in ios-core)
- Python bindings (PyO3) — `ios-py`
- C FFI bindings — `ios-ffi`
- Cross-platform CLI binary (`ios`)
- Protocol documentation for AFC, DTX, lockdown, OPACK, XPC

[Unreleased]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.21...HEAD
[0.1.21]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.20...v0.1.21
[0.1.20]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.19...v0.1.20
[0.1.19]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.18...v0.1.19
[0.1.18]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.17...v0.1.18
[0.1.17]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.16...v0.1.17
[0.1.16]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.15...v0.1.16
[0.1.15]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.14...v0.1.15
[0.1.14]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.13...v0.1.14
[0.1.13]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.12...v0.1.13
[0.1.12]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.8...v0.1.9
[0.1.8]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.7...v0.1.8
[0.1.4]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.2...v0.1.4
[0.1.2]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/oslo254804746/rust-ios-device/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/oslo254804746/rust-ios-device/releases/tag/v0.1.0
