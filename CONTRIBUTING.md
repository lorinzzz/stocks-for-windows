# Contributing to Stocks for Windows

Thanks for taking a look at the project! Issues and pull requests are welcome.

## Reporting bugs and suggesting features

Open a GitHub issue and include:

- What you expected and what happened instead (steps to reproduce).
- Your Windows version, and whether you ran a release build or built from source.
- The symbol and chart range involved for quote/chart issues.
- Screenshots if the problem is visual.

There are issue templates for bug reports and feature requests — use them when
they fit. For security problems, do **not** open a public issue; follow
[SECURITY.md](SECURITY.md).

## Development setup

Requirements: Windows 10/11 (x64), Rust with the MSVC toolchain, and Visual
Studio Build Tools with the **Desktop development with C++** workload. The full
instructions are in the [README](README.md#requirements).

```powershell
cargo build --locked
cargo test --locked --bins
cargo clippy --locked --bins -- -D warnings
```

CI runs the tests and Clippy on Windows for every pull request.

## Guidelines

- Keep the app **viewing-only**: no trading, order placement, accounts or
  brokerage connections.
- Match the existing style: the UI lives in `ui/` (Slint) and behavior in
  `src/` (Rust). The UI intentionally mirrors macOS Stocks — see
  `docs/design-spec.md` before changing layout.
- Add focused unit tests for data parsing and state changes in the module you
  touch.
- Keep changes small and explain the "why" in the pull request.
- Do not commit `target/`, `dist/` or any personal data. `%APPDATA%\stocks\`
  files are local and must never be committed.

## Data sources

Quotes, charts and symbol search use Yahoo Finance's public endpoints; news
comes from CNBC and Yahoo feeds. These are unofficial and may change. Please
avoid adding features that put heavy load on them, and do not scrape data
beyond what a normal user session needs.

## Commits and pull requests

- One logical change per pull request is ideal.
- Include a short description of the change, how you tested it, and any
  screenshots for UI changes.
- By contributing, you agree that your contribution is licensed under the
  project's GPL-3.0 license.
