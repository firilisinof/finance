# Contributing

Finance handles real bank data for one person. Changes favor refusing to act over guessing. Read [docs/architecture.md](docs/architecture.md) before changing the planning or import code.

## Environment

`nix develop` provides Rust, rustfmt, clippy, pkg-config and SQLite. Outside Nix, install a Rust toolchain of at least the `rust-version` in `Cargo.toml` and the SQLite development library.

## Checks

Run these before opening a pull request. CI runs the same ones.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
nix flake check
```

## Tests

- Add a failing test before implementing a change. A bug fix needs a regression test.
- Use invented data only: synthetic names, `example.org` addresses and made-up IDs. Never copy a real description, amount or identifier from the installation.
- Never call a real service. Inject the transport, as the existing tests do with closures, the Pluggy `Api` trait and the fake `gog` script.
- Keep tests independent of the current date where possible. CLI tests that must use today's date build their fixtures from `chrono::Local`.
- When an error can involve a credential, an ID or a private value, assert that the message does not contain it.

## Errors and output

- Report failures with `anyhow` and enough context to act on them, such as the sheet row, the provider and the HTTP status.
- Never format a URL, request, response body, token, session ID or cell value into an error. Map transport errors to a fixed message.
- Machine-readable output goes to stdout with `--json`. Errors go to stderr.

## Commits and pull requests

Write commit subjects as short imperative sentences that describe the effect, as in the existing history. Explain the reason in the body when it is not obvious from the diff. Keep each pull request to one concern, and update the README when behavior or configuration changes.

Never attach a database, a configuration file, command output or a screenshot from the installation to an issue or pull request.
