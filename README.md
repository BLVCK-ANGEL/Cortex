<h1 align="center">Cortex</h1>

<p align="center">
  <img src="app/assets/branding/cortex/app/cortex_256.png" width="112" alt="Cortex app icon">
</p>

<p align="center">
  <strong>A native Discord desktop client for Windows, built with Rust and GPUI.</strong><br>
  Based on Gravecord, with Cortex branding, customizable app icons, and built-in plugins.
</p>

<p align="center">
  <a href="#install"><img alt="Download for Windows" src="https://img.shields.io/badge/Download_for_Windows-5656E9?style=for-the-badge"></a>
  <a href="#portable"><img alt="Portable ZIP" src="https://img.shields.io/badge/Portable_ZIP-30363D?style=for-the-badge"></a>
</p>

<p align="center">
  <img alt="Windows 10 and 11 x64" src="https://img.shields.io/badge/platform-Windows_10_%2F_11_x64-0078D4">
  <img alt="Rust and GPUI" src="https://img.shields.io/badge/UI-Rust_%2B_GPUI-B7410E">
  <a href="LICENSE"><img alt="GPL 3.0 or later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-2EA44F"></a>
</p>

<p align="center">
  <img src="docs/media/hero.webp" width="900" alt="Gravecord desktop interface, the upstream basis for Cortex">
  <br><sub>Upstream Gravecord interface preview</sub>
</p>

<p align="center">
  <a href="#why-cortex">Why Cortex</a> ·
  <a href="#your-account-and-your-data">Your data</a> ·
  <a href="#built-in-plugins">Plugins</a> ·
  <a href="#known-missing-and-incomplete">Known limitations</a> ·
  <a href="#install">Install</a> ·
  <a href="#portable">Portable</a> ·
  <a href="#contributing">Contributing</a> ·
  <a href="#license">License</a> ·
  <a href="#credits-and-attributions">Credits</a>
</p>

> [!WARNING]
> Cortex is an unofficial Discord client. Using a third-party client may violate Discord’s terms and put your account at risk. Use Cortex at your own discretion.

## Why Cortex

- **Native desktop interface.** Rust and GPUI render the main interface. Embedded web content such as Activities and CAPTCHA uses WebView2 on Windows.
- **Discord features.** Browse servers and channels, send direct messages, join voice calls, use your camera, and share your screen.
- **Cortex customization.** Select an icon set under **Settings → Appearance**. Cortex uses its own application profile and credential namespace.
- **Plugin controls.** Browse plugins by category or use the title-bar Plugins button to search for one.

## Your account and your data

- **Discord account.** Cortex connects to Discord’s services for sign-in, messages, presence, and calls. Cortex uses your existing Discord account.
- **Credentials and local data.** Windows Credential Manager stores the sign-in token. Settings, cached data, and any enabled debug logs are stored locally.
- **Other services.** Embedded content, optional plugins, and release checks can contact external services. Plugin features such as translation and file uploads can send the content you select to the service they use.

See the [privacy documentation](PRIVACY.md) for connection and storage details.

## Built-in plugins

Cortex includes Rust implementations of plugins inspired by Vencord and Equicord, alongside Cortex additions such as **Cortex Toolbox**. Open **Plugins** from the title bar to search and manage them.

The master switch pauses plugin behavior while retaining your existing selections. **Enable plugins in bulk** changes individual selections together. Plugins with features such as recording, logging, or external integrations use individual switches. See the [plugin catalog](PLUGINS.md) for details and implementation status.

## Known missing and incomplete

- **Sign-in:** Some account flows, including phone verification and suspended-account pages, remain incomplete.
- **Voice and sharing:** Go Live has gaps around exclusive fullscreen, adapting resolution on weak connections, and native HDR output.
- **Desktop features:** Parts of Game Overlay, Activities, Nitro, Shop, Discover, and Quests are incomplete.
- **Navigation and accessibility:** Some invite, gift, and template deep links remain incomplete. Screen reader support is missing.
- **Platforms:** Windows x64 is the primary target. Linux support is experimental. macOS is unsupported.

## Install

1. Open the **Releases** page in the Cortex repository.
2. Download the Windows x64 installer, packaged as `cortex-setup.exe`.
3. Run the installer and follow the prompts. The installer checks for the WebView2 Runtime.
4. Launch **Cortex** from the Start menu.

See the [installer documentation](docs/installer.md) for packaging details. In-app update installation requires a configured, signed Cortex release feed.

## Portable

1. Download `cortex-portable.zip` from the Cortex release assets when available.
2. Extract the entire ZIP and keep `app/assets` beside `cortex.exe`.
3. Run `cortex.exe` from the extracted folder.

To update the portable copy, download and extract the new archive. The portable build uses Cortex’s local Windows profile for settings and sign-in.

## Contributing

Open an issue in the Cortex repository for a bug or feature request. For bugs, include the Cortex version, Windows version, steps to reproduce, and what you expected to happen. Remove account details and tokens from any logs or screenshots you share.

For code changes, build from the repository root with `Build-Cortex.cmd`, verify the affected feature, and open a pull request describing the change and how you tested it.

## License

Cortex is distributed under the **GNU General Public License v3.0 or later**. Keep the upstream copyright and attribution notices when redistributing modified versions. See [LICENSE](LICENSE) and [NOTICE](NOTICE) for the full terms.

## Credits and attributions

- [Gravecord](https://github.com/LoreanXavier/gravecord), by LoreanXavier and the Gravecord contributors, is the upstream project Cortex is based on.
- [GPUI](https://github.com/zed-industries/zed) (Apache-2.0) powers the native UI.
- [Serein](https://github.com/ViceVerse-cz/Serein) (MIT or Apache-2.0) provided code adapted for voice, credentials, media, and networking. The networking code also uses [wreq](https://github.com/0x676e67/wreq) and [wreq-util](https://github.com/0x676e67/wreq-util).
- [Yapfast](https://github.com/yapfast/yapfast) (GPL-3.0) served as a protocol reference.
- [Vencord](https://github.com/Vendicated/Vencord) and [Equicord](https://github.com/Equicord/Equicord) (GPL-3.0-or-later) informed the built-in plugin implementations.
- [ClearURLs Rules](https://github.com/ClearURLs/Rules) (LGPL-3.0) provides bundled URL-cleaning rules.
- [DPDFNet](https://github.com/ceva-ip/DPDFNet) by Ceva (Apache-2.0) provides noise suppression. Voice tests use samples from the CSTR VCTK corpus (University of Edinburgh, CC BY 4.0).
- Discord serves fonts and some artwork at runtime. See the [upstream README](docs/UPSTREAM_README.md) for attribution details.

