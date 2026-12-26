# Cortex

Cortex 0.7.0-cortex.1 is a rebranded fork of **Gravecord 0.7.0** by [LoreanXavier and the Gravecord contributors](https://github.com/LoreanXavier/gravecord). It retains the native Rust/GPUI architecture and existing features; this first revision is branding only, not a bug-fix release.

![Cortex app icon](app/assets/branding/cortex/app/cortex_256.png)

- Default: Classic Gradient, supplied by the user.
- Appearance > Icon Set: supplied icon designs and existing custom picture selection.
- Distinct Cortex executable, installer, profile/cache and credential namespace; no automatic migration from Gravecord.
- The updater will not use upstream release binaries. A Cortex-specific signed release repository must be configured before enabling automatic updates.

Cortex is an unofficial third-party client, not affiliated with or endorsed by Discord. See the upstream documentation for feature details and limitations. Its performance numbers describe the upstream project, not a benchmark of this fork.

The original license and attribution remain in [LICENSE](LICENSE), [NOTICE](NOTICE), and [upstream README](docs/UPSTREAM_README.md).

## Cortex plugin and support settings

Plugins are grouped into folders by their primary category. The master switch
pauses plugin behavior while retaining individual selections. **Enable plugins
in bulk** changes individual selections in one action. Recording, logging,
third-party integrations and other sensitive plugins use individual switches.

The title-bar Plugins button opens a compact, searchable list even when the
Cortex Toolbox plugin is off. The Toolbox plugin still offers its own channel
header shortcut and optional quick actions.

Report a bug and Pull requests open the Cortex GitHub repository. The Stable,
Nightly, and Previous releases links are manual. In-app update installation
requires a configured signed Cortex feed. Previous releases can be installed
manually if the desired artifact is published.

## Building from source


**Requirements**

- Windows, x64.
- Git.
- Rust through `rustup`. The toolchain is pinned in `rust-toolchain.toml` (1.100.1 (platform-neutral), with
  rustfmt and clippy); rustup installs it on the first build.
- The MSVC build tools (Visual Studio Build Tools with the C++ workload), as Zed's Windows build requires.
- For BoringSSL, which the connections to Discord are built on: CMake, NASM and LLVM (for `libclang`; set
  `LIBCLANG_PATH` to its `bin` folder if it is not on `PATH`). CMake picks the wrong runtime settings for a NASM
  whose path contains `Microsoft` (a WinGet install under `AppData\Local\Microsoft\WinGet`): put a copy of
  `nasm.exe` in a folder without that word first on `PATH`.

**Windows build:** Run `cargo build --locked --release --bin cortex`.
Copy `app/assets` into an `app` folder beside the executable before launching.

**Linux (experimental, [#2](https://github.com/LoreanXavier/gravecord/issues/2))**

The workspace builds on x86_64 Linux and the app has run there under X11; Wayland and Vulkan rendering, which gpui
supports, are not tested on real desktops yet. The tray, system-wide keybinds, screen sharing and the camera are
implemented. Sharing system audio,
the overlay, game clips and web content (Activities, embedded players) are not
available there yet. On Ubuntu 24.04:

```bash
sudo apt-get install build-essential clang libclang-dev cmake nasm pkg-config libxkbcommon-dev \
  libxkbcommon-x11-dev libwayland-dev libx11-dev libx11-xcb-dev libvulkan-dev libasound2-dev libdbus-1-dev \
  libfontconfig-dev libfreetype-dev libssl-dev libzstd-dev libglib2.0-dev libspeechd-dev
RUSTUP_TOOLCHAIN=1.100.1 cargo build --release -p cortex
```

`rust-toolchain.toml` pins the same release across platforms, so `RUSTUP_TOOLCHAIN=1.100.1` picks the same Rust release for
Linux. `cargo xtask package-linux` writes a tarball (the binary, `app/assets`, a desktop entry and `install.sh`)
to `cortex-dist/linux`; `--arch` adds an Arch package, `--appimage` a self-updating AppImage and `--release` both,
with a `SHA256SUMS` file for everything it made (see
[docs/installer.md](docs/installer.md#linux)). `packaging/arch/PKGBUILD` also builds from source with makepkg. The sign-in token is kept in the Secret Service (GNOME Keyring, KWallet); without one it
is kept in a file only the user can read.

**Workspace commands** (`cargo xtask <command>`, an alias in `.cargo/config.toml`):

| command | what it does |
| - | - |
| `package` | Builds the installer `cortex-setup.exe` and a portable folder in `cortex-dist` next to the repository. `--channel nightly` builds a tester build. |
| `package-linux` | On Linux: the release tarball in `cortex-dist/linux`, with `--arch` the Arch package and with `--appimage` the self-updating AppImage. `--channel nightly` builds a tester build. |
| `parity [--screen X]` | Layout-tree and pixel comparison of a screen against the official captures. |
| `drift` | Re-captures screens and compares them with the official ones. |
| `plugins-off` | Proves that the app with its plugins off matches the app without plugin code. |
| `perf` | Startup and frame-time measurements against the budgets. `--replay <folder>` runs against a recorded session instead of Discord. |
| `replay serve <folder>` | Serves a recorded session as a local Discord. |
| `headless <exe> ...` | Runs a program on a hidden desktop, for captures. |
| `gaps` | Lists interface text of the pinned build that cortex never shows. |
| `snapshot pin`, `client` | Pin and extract an official build, and drive the official capture client. |

`parity`, `drift`, `gaps`, `snapshot`, `client` and `report` read the `design/` folder: the extracted official build
and its captures. That folder is local only and not in the repository. The capture-based commands also need a test
account token in a gitignored `secrets.toml`. Building, running, `cargo test` and `package` need neither.

**About `cargo xtask package` and the release key.** The first time it runs it creates a signing seed in
`%USERPROFILE%\cortex-release-keys`, or in the folder named by `CORTEX_RELEASE_KEYS`. It then writes the matching
public key into `app/src/release_key.rs` and stops: a package is made only from a clean tree, so commit that change on
your own branch (not in a pull request) and run it again. `--check` runs the clean-tree and branch checks alone, and
`--allow-dirty` makes a local test package from any tree, stamped dirty. `--unsigned` packages without a key and
leaves `app/src/release_key.rs` as committed; installed copies do not take such a package as an update. If you publish
your own builds, build with `CORTEX_UPDATE_REPOSITORY=https://github.com/<you>/<repo>` so your copies look for
updates in your releases.

**Before sending a change:**

```bash
cargo fmt
cargo clippy -- -D warnings
cargo test
```


See [CORTEX_REBRAND.md](CORTEX_REBRAND.md) for branding changes and [BUILD_REPAIR.md](BUILD_REPAIR.md) for the current build repair and validation.
