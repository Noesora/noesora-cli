# Contributing to Noesora CLI

## Prerequisites

- Rust stable toolchain (`rustfmt` component installed)
- Node.js `>=18`
- A sibling checkout of `noesora-engine` at `../noesora-engine` checked out to the exact commit listed in `.github/engine-revision`

## Local verification

Run these checks before opening a pull request:

```bash
cargo fmt --check
cargo check --locked --all-targets
cargo test --locked
npm test
```

## Pull request guidelines

- Keep pull requests small and focused on one fix or feature.
- Do not change `.github/engine-revision` unless the PR specifically updates the paired Engine pin.
- Include exact local verification commands and results in the PR description.
- Keep documentation honest about supported platforms and release state.

## License

By contributing, you agree that your contributions will be licensed under the Apache License 2.0 (see [LICENSE](LICENSE)).
