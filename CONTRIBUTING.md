# Contributing

Thanks for helping. Bug reports, fixes and new tests are all welcome.

## Before you start

- cliproxy-rs reads CLIProxyAPI's `config.yaml` and credential files and serves the same client routes and Management API for the providers it keeps. Working behaviour for real clients and providers is the goal: provider documentation, first-party clients and verified wire behaviour decide what is correct. CLIProxyAPI's Go code is a useful source, not a reference that must be matched byte for byte. Codex follows its own [wire contract](docs/codex/CONTRACT.md).
- If a change alters something an operator moving from CLIProxyAPI would notice (a setting, a credential file, a route, a response shape or a Management API answer), add a note to [docs/DIFFERENCES-FROM-GO.md](docs/DIFFERENCES-FROM-GO.md).
- For a larger change, open an issue first so we can agree on the approach.

## Building and testing

You need Rust (stable) and a C compiler and linker (`cc`, for ring, zstd and the bundled SQLite). TLS is rustls on ring: the build needs no `cmake`, `clang`, `perl` or bindgen, and `crates/cliproxy/tests/build_dependencies.rs` fails if a package that does (BoringSSL, aws-lc, OpenSSL) enters `Cargo.lock`. Set `CPA_TEST_PG_BIN` to your PostgreSQL `bin` directory to run the storage tests. With `CPA_TEST_NO_SKIP=1`, missing PostgreSQL binaries fail those tests instead of skipping them.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test -p cliproxy-internal --features media-relay,pprof --lib --locked
```

This fork has no GitHub Actions workflows. Run these checks locally before opening a pull request.

Tests use local mock upstreams only. Never point a test at a real provider or use a real account or key, and run the tests with external network access blocked and loopback available. The release link and the larger test binaries use a lot of memory, so on a small machine set `CARGO_BUILD_JOBS=2`.

Write tests from supported API contracts, explicit Rust input tables, and independently specified protocol examples. Test generated JSON by its values. Test native passthrough and untouched JSON spans by their bytes. Historical recordings may supply regression inputs, but recorded Go output does not define correctness. Never generate expected output by running the implementation under test. Casing comes from the input contract: use Rust Unicode conversion for text and ASCII conversion for protocol tokens, retaining existing identity compatibility where required.

Tests check behaviour. Do not add benchmark scores, wall-clock speed bounds, allocation counts or memory limits as test assertions or CI gates ([#45](https://github.com/zakstak/cliproxy-rs/issues/45)). Tests of a configured timeout, a cancellation or a resource limit that protects the server are behaviour and are welcome.

The dashboard is server-rendered Rust in `crates/cliproxy-internal/src/gateway/dashboard`; its tests run with the rest (`cargo test -p cliproxy-internal --test gateway_dashboard`). No Node or npm is needed. See [Architecture](docs/ARCHITECTURE.md#dashboard).

## Code layout

The backend is one internal library and one executable. See [Architecture](docs/ARCHITECTURE.md) for module ownership, request tracing and test targets.

## Pull requests

- Keep each pull request to one change, with a test that fails without it.
- Request bodies are forwarded byte for byte unless a ported rule rewrites them; do not re-serialize JSON just to pass it through.
- Never log or forward credentials or client keys to the wrong side.
- Mark a deliberate simplification with a `ponytail:` comment that names its limit and how to lift it.
- Run the local checks above. This fork builds for Linux only; native Windows and macOS builds must stop with the Linux-only error in `crates/cliproxy-internal/src/lib.rs`.

By contributing you agree that your work is released under the [MIT license](LICENSE).
