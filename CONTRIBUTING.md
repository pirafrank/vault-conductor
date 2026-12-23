# Contributing to vault-conductor

Thank you for your interest in contributing to `vault-conductor`!

## Code of Conduct

Please review and follow our [Code of Conduct](CODE_OF_CONDUCT.md) in all project spaces.

## Getting Started

1. Fork the repository and create a branch from `main`:
   - `feat/<short-name>` for new features
   - `fix/<short-name>` for bug fixes
   - `refactor/<short-name>` for refactoring
   - `docs/<short-name>` for documentation updates
2. Ensure you have a Rust toolchain matching `rust-toolchain.toml` (MSRV is defined in `Cargo.toml`).
3. Install `just` (optional, recommended) to run standard checks.

## Development Workflow

Before opening a pull request, run:

```bash
just pre-commit   # cargo fmt -- --check && cargo clippy --all-targets --no-deps -- -D warnings
just pre-push     # cargo check --all-targets && cargo test -- --nocapture
```

Additional useful recipes:

```bash
just docs-verify-all
just msrv
just man
just audit
just licenses
```

## Commit Messages

This repository follows [Conventional Commits](https://www.conventionalcommits.org/):

- `feat: ...`
- `fix: ...`
- `refactor: ...`
- `docs: ...`
- `perf: ...`
- `test: ...`
- `chore: ...`

## Security Issues

Please do **not** open a public issue for security vulnerabilities. Follow the instructions in [SECURITY.md](SECURITY.md).
