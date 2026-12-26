# Third-party notices

SimpleBrowser's own source code is under the MIT License (see `LICENSE`). It uses the
components below, which keep their own licenses.

The finished program and `SimpleBrowser-Setup.exe` contain Slint (used under GPL-3.0) and
libmpv (GPL). The binaries as a whole are therefore distributed under the terms of the GNU
General Public License, version 3. The complete source is this repository, together with the
sources linked below.

## Slint

https://slint.dev, https://github.com/slint-ui/slint. Copyright © SixtyFPS GmbH.
Available under GPL-3.0-only, the Slint Royalty-free License 2.0 or a commercial license.
`vendor/i-slint-renderer-software` is a modified copy of the crate with the same name; what
was changed and the license texts are in `vendor/`.

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)

## Windows Terminal

The text contrast correction in the patched renderer is ported from
https://github.com/microsoft/terminal, Copyright © Microsoft Corporation, MIT License; see
`vendor/i-slint-renderer-software/LICENSES/MIT-Windows-Terminal.txt`.

## mpv / libmpv

https://mpv.io, https://github.com/mpv-player/mpv. GPL-2.0-or-later. The installer contains
`libmpv-2.dll` unmodified from https://github.com/shinchiro/mpv-winbuild-cmake/releases, which
includes FFmpeg (https://ffmpeg.org) and other libraries; the build scripts and the sources of
every library are listed there.

## adblock-rust

https://github.com/brave/adblock-rust. MPL-2.0, used unmodified.

The filter lists (EasyList, EasyPrivacy, Frellwit's Swedish Filter, uBlock filters) are not part
of the program. It downloads them from their own addresses; see `README.md` for their licenses.

## Microsoft Edge WebView2 and wry

The WebView2 loader is © Microsoft Corporation (BSD-3-Clause). wry
(https://github.com/tauri-apps/wry) is Apache-2.0 OR MIT.

## Inter

The font Inter (https://rsms.me/inter) is under the SIL Open Font License 1.1; see
`crates/app/ui/fonts/OFL.txt`.

## Other Rust crates

The remaining dependencies are listed in `Cargo.lock`. They are under MIT, Apache-2.0, BSD,
ISC, Zlib, BSL-1.0, CC0, Unlicense or Unicode-3.0. `cargo metadata` shows the license of each.

## Trademarks

Twitch and the Twitch logo are trademarks of Twitch Interactive, Inc. SimpleBrowser is not
affiliated with or endorsed by Twitch.
