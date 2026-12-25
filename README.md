<p align="center"><img src="assets/icon.png" width="112" alt="Madify icon"></p>

<h1 align="center">Madify</h1>

<p align="center"><b>Source code of Madify — a lightweight web browser for Windows 10 and 11, written in Rust.</b></p>

<p align="center">
  <a href="https://github.com/BT-Studio-dev/Madify-Source/releases/latest"><b>Download</b></a>
  &nbsp;·&nbsp; <a href="https://getmadify.github.io/">Website</a>
  &nbsp;·&nbsp; <a href="https://github.com/BT-Studio-dev/Madify-Source">Releases &amp; issues</a>
  &nbsp;·&nbsp; <a href="#contributing">Contributing</a>
</p>

Madify is a free, lightweight web browser for Windows. The whole app — window, tabs, menus, settings, home page — is native Rust, about 1.4 MB. Web pages are rendered by Microsoft's WebView2 (Chromium). Windows 11 already includes the WebView2 Runtime; on a clean Windows 10 the installer downloads it from Microsoft, and Madify offers the same install itself if needed. The web engine only starts when you open a website.

This repository holds the full source. Releases, the download, documentation, and the issue tracker live in the [BT-Studio-dev/Madify-Source](https://github.com/BT-Studio-dev/Madify-Source) repository.

## Build

You need [Rust](https://rustup.rs/) with the MSVC toolchain on 64-bit Windows.

```powershell
.\build.ps1 -Test
```

This runs the tests and writes `Madify.exe`, `Madify-Setup.exe`, and `Madify-Portable.zip` to `dist\`. Drop `-Test` to skip the tests. The portable zip also contains this source code, in `Madify\source`, without the screenshots; `build.ps1` works from there too. To build just the browser binary:

```powershell
cargo build --release -p madify
```

## Project layout

| Path | What it is |
| --- | --- |
| `src/` | The browser: window, tabs, UI drawing, settings, home page, extensions |
| `src/engine.rs` | WebView2 integration (the Chromium web engine) |
| `src/crx.rs`, `src/ext.rs` | Chrome Web Store extensions (CRX3 download and management) |
| `src/passwords.rs` | Import of passwords from a CSV file into the profile's own encrypted store |
| `src/translate.rs` | Page translator and quick translate, contributed by [PhamTriHien](https://github.com/PhamTriHien) |
| `src/google.rs`, `src/sync.rs` | Optional Google sign-in (OAuth) and sync |
| `setup/` | The installer and uninstaller (one self-drawn exe) |
| `assets/` | Icon, logo, and `lang.txt` (the six-language string table) |
| `store/` | Microsoft Store packaging |
| `build.ps1` | Builds the browser, the installer, and the portable zip into `dist\` |

Interface strings are keyed in Indonesian in the code and translated in `assets/lang.txt` as `id|en|es|zh|ar|vi`. The tests check that every key is present in all six languages.

## Contributing

Contributions are welcome — bug fixes, features, translations, and documentation.

1. Open an [issue](https://github.com/BT-Studio-dev/Madify-Source/issues) first for anything larger than a small fix, so we can agree on the approach.
2. Fork, create a branch, and make your change. Keep it focused.
3. Run `.\build.ps1 -Test` and make sure the tests pass.
4. Open a pull request describing what changed and why.

Please keep the code style consistent with what is already there. Contributors agree to the [Contributor License Agreement](CLA.md) with a comment in their first pull request.

## Google sign-in (optional)

Google sign-in needs a `google.json` OAuth client file from Google Cloud. It is read at build time (and at runtime from beside `Madify.exe` or the data folder) and is intentionally **git-ignored** — it is never committed. The browser builds and runs fine without it; Google sign-in is simply disabled.

## License

[MIT](LICENSE) © 2026 madriztra. The [CLA](CLA.md) applies to contributors only.

Madify renders pages with Microsoft WebView2, which is made by Microsoft and governed by Microsoft's own terms.
