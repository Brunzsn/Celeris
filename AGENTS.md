# Agent instructions

## Check and test with Forge (debug)

- Use `forge` as a drop-in replacement for `cargo` for debug check and test commands, e.g.:
  - `forge check --workspace --all-targets`
  - `forge test --workspace`
- `forge` takes the same arguments as `cargo`; its content-addressed store makes rebuilds fast, including in fresh worktrees.
- On Windows MSVC hosts, ensure `FORGE_EXPERIMENTAL_WINDOWS=1` is set in the shell environment before invoking `forge` (without it, Windows units silently fall back to LLVM).
- Do not run `forge clean` or `forge store gc` unless the user asks.

## Release builds use Cargo, only when asked

- Use `cargo` (not `forge`) for release builds, e.g. `cargo build --release`.
- Do not run release builds unless the user explicitly asks for a release build, or asks for live `lv` code testing (running Levitas scripts against a built `lv` binary). Debug check/test above are sufficient for verification otherwise.
