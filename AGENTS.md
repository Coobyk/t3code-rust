# T3RS agent notes

This repository is an unofficial Rust/Rune rewrite of `pingdotgg/t3code`.

- Read `REWRITE.md` before editing. It defines crate ownership and parallel-agent collision rules.
- Rune is pinned in the workspace root. Every Rune dependency and `[patch.crates-io]` entry must keep the same URL and revision.
- The upstream TypeScript source is not vendored. Sparse-clone `https://github.com/pingdotgg/t3code` when porting behavior; do not commit upstream source into this repository unless explicitly asked.
- Backend ownership boundaries mirror upstream: contracts at the wire boundary, pure orchestration in core, side effects in services, SQLite projections/event store in persistence.
- Prefer small modules over god files. Keep tests close to behavior.
- Do not commit secrets, machine-local paths, implementation plans, or agent scratch notes.

## Linux Rune builds

If linking fails for `xkbcommon` or `dbus-1`, run `scripts/linux-linker-shims.sh` and retry. The workspace `.cargo/config.toml` already adds `/tmp/xkbdev` to the linker search path.
