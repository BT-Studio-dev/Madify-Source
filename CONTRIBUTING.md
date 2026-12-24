# Contributing to Madify

Thanks for wanting to help. Bug fixes, features, translations, and documentation are all welcome. Madify is licensed under the [MIT license](LICENSE). Contributors also agree to the [Contributor License Agreement](CLA.md) (CLA).

## Before you start

For anything larger than a small fix, open an [issue](https://github.com/madriztra/Madify/issues) first so we can agree on the approach before you spend time on it.

## Making a change

1. Fork this repository and create a branch for your change.
2. Build and test on 64-bit Windows with the MSVC Rust toolchain:
   ```powershell
   .\build.ps1 -Test
   ```
   The tests must pass. See the [README](README.md#build) for build details and the project layout.
3. Keep the change focused, and match the style of the surrounding code.
4. Open a pull request that says what changed and why.
5. In your first pull request, agree to the [CLA](CLA.md) with this comment: `I have read the Madify CLA, version 1.0, and I agree to it.` You keep the copyright to your work.

## Translations

Interface text lives in `assets/lang.txt`, one line per string as `id|en|es|zh|ar|vi` (Indonesian, English, Spanish, Chinese, Arabic, Vietnamese). Keep the number of `{}` placeholders the same across all six columns — the tests check this.

## Security

Please do not open a public issue for a security problem. Use [private vulnerability reporting](https://github.com/madriztra/Madify/security/advisories/new) instead.
