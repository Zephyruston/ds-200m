# Repository Guidelines

## Project Structure & Module Organization

This repository is a single Rust CLI binary. Application code lives in `src/main.rs`, including argument parsing, CodeBuddy JSONL scanning, quota-window resolution, reporting, and the `#[cfg(test)]` module. `Cargo.toml` defines dependencies; `Cargo.lock` should be committed for reproducible builds. User-facing behavior and data semantics are documented in `README.md`. Build artifacts belong in `target/` and must not be committed.

## Architecture Overview

**Core invariant:** each model has its own quota window (24h for deepseek/hy4, 5h for kimi) starting at that model's first call in the current usage period. It does not start at calendar midnight or at a file's modification time. Models are resolved independently, and the built-in rules can be overridden by `~/.config/ds-200m/rules.toml` or `--rules`. The default report covers deepseek and hy4; kimi is available via `--model kimi`.

`ds-200m` reads model usage from `~/.codebuddy/projects/**/*.jsonl`. When `providerData.rawUsage.quota.reset_at` is available, it defines the window end and the start is one rule-window earlier. Without `reset_at`, reconstruct the first call from historical session data. Scan all session history: older records may be required to identify the current window start, but only events inside the resolved window contribute to usage totals.

## Build, Test, and Development Commands

```bash
cargo build                 # Compile the debug binary
cargo run                   # Run with default models
cargo run -- --model deepseek --json
cargo test                  # Run unit tests
cargo fmt -- --check        # Verify formatting
cargo clippy --all-targets -- -D warnings
```

Use `cargo run -- --help` to review CLI options. Install locally with `cargo install --path .`.

## Coding Style & Naming Conventions

Follow standard Rust style and `rustfmt`: four-space indentation, `snake_case` for functions and variables, `PascalCase` for types, and `SCREAMING_SNAKE_CASE` for constants. Keep changes focused and preserve existing JSON fields and human-readable output unless intentionally versioning the interface. Add comments only for non-obvious quota, timestamp, or deduplication logic.

## Testing Guidelines

Tests use Rust's built-in test framework and descriptive `snake_case` names. Add regression tests for window boundaries, expired windows, token aggregation, deduplication, and output formatting. Run `cargo test` before submitting changes; there is no separate coverage threshold.

## Commit & Pull Request Guidelines

Recent history uses Conventional Commits such as `feat:`, `fix:`, and `docs:`. Write concise, imperative commit subjects. Pull requests should explain the motivation, list behavior changes, link relevant issues, and include validation commands and results. Update `README.md` when CLI behavior, output schemas, or data semantics change.

## Security & Configuration

Never commit CodeBuddy session data, credentials, `.env` files, or logs. Use `--home <path>` when testing against an alternate CodeBuddy data directory.
