# Contributing

Finance handles real bank data for one person. Changes favor refusing to act over guessing. Read [docs/architecture.md](docs/architecture.md) before changing the planning or import code.

## Environment

`nix develop` provides Rust, rustfmt, clippy, jq, pkg-config and SQLite. The Nix build links the SQLite library that pkg-config finds. Outside Nix, install jq, pkg-config, the SQLite development library and Rust at or above the `rust-version` in `Cargo.toml`.

## Checks

Run these before opening a pull request. GitHub Actions runs the tests on both stable Rust and the minimum version declared in `Cargo.toml`. It also runs formatting, Clippy and the Nix check.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
nix flake check
```

## Tests

- Add a failing test before implementing a change. A bug fix needs a regression test.
- Use invented names, `example.org` addresses and synthetic IDs. Never copy a real description, amount or identifier from the installation.
- Never call a real service. Inject the transport, as the existing tests do with closures, the Pluggy `Api` trait and the fake `gog` script.
- Keep tests independent of the current date where possible. CLI fixtures that need today's date use `test_day()` and the shared subprocess time zone in `tests/cli.rs`.
- When an error can involve a credential, an ID or a private value, assert that the message does not contain it.

## Errors and output

- Report failures with `anyhow` and enough context to act on them, such as the sheet row, the provider and the HTTP status.
- Never format a URL, request, response body, token, session ID or cell value into an error. Map transport errors to a fixed message.
- Machine-readable output goes to stdout with `--json`. Errors go to stderr.

## Commits and pull requests

Write commit subjects as short imperative sentences that describe the effect, as in the existing history. Explain the reason in the body when it is not obvious from the diff. Use a separate branch and one pull request per concern. Update the README when behavior or configuration changes.

Never attach a database, a configuration file, command output or a screenshot from the installation to an issue or pull request.
