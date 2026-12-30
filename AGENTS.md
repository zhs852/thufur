# AGENTS.md

Thufur is a cross-platform virtual machine app with its own VMM. [ARCHITECTURE.md](ARCHITECTURE.md) maps the source tree, [BUILDING.md](BUILDING.md) covers building and testing, and [tests/README.md](tests/README.md) lists the suites.

## Commands

- `make` lists the targets. Run the checks that cover your change. `make check-metal` runs the same suites as `make check` under Metal validation, so use it instead for Metal changes.
- Before finishing, run `make format`, `make check-format` and `cargo clippy --workspace --all-targets --offline --locked -- -D warnings`.

## Rules

- Shared code names roles and capabilities, never a platform. Platform code stays in platform modules.
- Apache-2.0 libraries must not depend on GPL crates. `make check-format` runs [`script/check-licenses`](script/check-licenses) to verify this.
- Validate guest input strictly and report capabilities truthfully. Never hide a rejected command to get a picture on screen.
- Saved formats stay readable: `config.toml` and `hardware.json` default missing keys and ignore unknown ones, changed device sections need a migration, and `tests/formats` must keep reading.
- Change versions only at release: app, crates, `DriverVer`, Thufur Tools, protocols and saved state. Say when a change needs a new one.
- Prefer Rust, and safe code where it works.
- Comments explain only a non-obvious why. Don't use them to organize or summarize code, or to narrate its history.
- UI text goes in the localization resources, translated into every language they already have. Reuse their existing terms, and the platform's own for system features.
- Extend an existing script, `make` target or `thufur` command before adding one, and add one only for a recurring task. Keep one-off probes out of the repository.
- Use [Conventional Commits](https://www.conventionalcommits.org/) (`type(scope): summary`, one coherent change per commit). Note AI help with `Assisted-by: <Tool> (<Model>)`, one line per tool, with no email or extra text. Keep `Co-authored-by:` for humans.

## Tests

- Extend an existing test before adding one, and add one only for behavior that could regress unnoticed. Don't test what the compiler guarantees or mirror the implementation.
- Check guest compatibility on a real guest, since a passing build doesn't show it.
