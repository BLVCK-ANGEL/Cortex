# Cortex rebrand — revision 1

**Base:** Gravecord main source ZIP, app package version 0.7.0.
**Fork version:** 0.7.0-cortex.1 (package `cortex`, executable `cortex.exe`).
**Scope:** Branding and fork isolation only. No attempt to fix the upstream issues shown in the user's screenshot.

## Changes

- Cortex name, app/window and notification titles, tray menu, settings navigation, Windows executable resources, installer and uninstaller identity, Linux desktop entry and package paths.
- Classic Gradient selected as the default (first numbered supplied icon). All 29 supplied Cortex artworks are available in Appearance > Icon Set, along with the upstream legacy icon and the custom-picture option.
- Native 16/20/24/32/40/48/64/256 px ICO frames, correctly sized installer, taskbar and tray assets, tinted Cortex mark, login wordmark and a transparent animated Cortex splash.
- Preset/custom art is applied to the Home/Direct Messages button, native Windows window icon and ordinary/unread system tray icon. Voice-connected, mute, deafened and speaking indicators intentionally keep the upstream state-specific artwork. A restart toast follows icon selection. OS-pinned shortcuts/installer icons retain the default embedded artwork; Linux desktop launchers also keep the default app art.
- New independent local storage, Credential Manager/Secret Service identity, startup/instance identifiers and packaging naming. Existing credentials/settings are not migrated from Gravecord automatically. The default Discord deep-link handler remains an opt-in integration of the original application.
- Original assets are retained byte-for-byte in `branding-source/`, outside packaged runtime assets. The original license, NOTICE and upstream credit in the Cortex settings page are retained.
- The upstream release key has been removed. Automatic updater checks and launch-time update installation are disabled unless a separate Cortex release repository is set at compile time with `CORTEX_UPDATE_REPOSITORY` and packaging supplies a real distinct Ed25519 public key. This prevents the fork from replacing itself with Gravecord. No Cortex release server has been created. Manual source/binary updates only for now.

## Build from the source ZIP

This is the historical rebrand record. See [README.md](README.md) for current build instructions.

## Validation performed

- Rustfmt parsed 272 changed Rust files successfully (syntax parsing only; not full type-checking).
- Direct Rust tests: 3 version resource tests and 6 shared update mark/installer rendering tests passed (9 unique tests).
- TOML parse of 28 Cargo manifests/lock; version/package matched across Cargo.toml and Cargo.lock.
- Original license and NOTICE identical. All 29 supplied originals verified byte-for-byte. All 29 256px variants, eight ICO frame sizes, tray bitmap dimensions, SVG XML and the 200×200 splash's 144 playback ticks were checked.
- Compile-time literal include paths all resolved. GPUI patch structure validated via `git apply --stat`, not applied here.
- At the time of the initial rebrand, full `cargo check -p cortex --locked --offline` could not complete. The original upstream toolchain was rejected by this host's rustup; overriding with installed stable then failed because the pinned Git dependency `zed-industries/async-process` is unavailable offline. The ZIP also requires the external vendor/zed checkout.

**Limitations:** No full executable, installation, live Discord login, call, stream, active icon-switch or Linux GUI test was run. Existing functionality is retained in source; it is not certified working. Bug investigation and functional changes are deferred to the next revision.
