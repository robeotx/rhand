# Contributing to rhand

rhand is licensed `MIT OR Apache-2.0`; contributions are accepted under the same terms.

## Dev loop

rhand v0.0.5 builds and is tested on Linux only. Install Git, Python 3 and the acl tools. Use an ACL-capable temporary filesystem.

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

The default suite is hermetic: real local processes, replay of real captures, and
pure logic. Use mocks only where the behavior cannot be produced for real on
demand (for example provider failures), and explain why in a comment.

Live tests need real installed, authenticated CLIs or native stores. They are
`#[ignore]`d by default and fail loudly if forced without `RHAND_LIVE=1`.
`free_` tests spend no model calls; `paid_` tests spend real calls. Use the cheapest
models and tiny prompts. Run only the groups your account permits. The second command can incur charges.

```sh
RHAND_LIVE=1 cargo test --workspace -- --ignored free_
RHAND_LIVE=1 cargo test --workspace -- --ignored paid_
```

Rows append JSON to `$RHAND_LIVE_REPORT` (default `.tmp/live-report.ndjson`).
The API fixture recorder is outside this gate; see `crates/rhand-api/tests/live.rs`.
`rhand-mock` (`crates/rhand-cli/src/bin/rhand-mock.rs`) supports necessary fake
harness scenarios via binary overrides such as `RHAND_CLAUDE_BIN`.

## Adding or changing an adapter: fixtures first

1. Capture a real stream from the real CLI into `fixtures/<harness>/*.ndjson`; record the
   harness version and capture command in `fixtures/<harness>/README.md`.
2. Write a replay test that feeds the fixture through the parser (see
   `crates/rhand-claude/tests/replay.rs`): success implies terminal evidence, no `Unknown` events.
3. Add an `rhand-mock` scenario and an E2E test through the `rhand` binary.
4. Only then mark a capability `Supported`, citing the fixture that proves it.

Full guide: [docs/adapters/WRITING-AN-ADAPTER.md](docs/adapters/WRITING-AN-ADAPTER.md).
For a plain CLI that needs no live events, use the declarative TOML adapter
([docs/adapters/generic.md](docs/adapters/generic.md)) instead of Rust.

## Commits

- Small, focused commits; imperative subject line (`claude: classify rate limit from stderr`).
- Stage files explicitly by name; never `git add -A`.
- Never commit `.env*` files, credentials, or unsanitized session captures. A fixture captured from a real CLI must be scrubbed of your home path, username, and the `system/init` inventory (skills, agents, MCP servers, plugins) before it is committed; keep the line count unchanged, because tests cite lines.
- Report security problems privately, not as issues or pull requests: see [SECURITY.md](SECURITY.md).
- Tests pass before pushing.
