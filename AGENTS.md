# AGENTS.md

Rules for any agent working in this repository. Non-negotiable unless the human explicitly overrides them.

## Git workflow

- GitHub flow: short branches off `main`, one branch = one topic, merge to `main` once CI is green. No develop/release branches.
- Conventional Commits everywhere: `feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`, `perf:`, `ci:`, optional scope (`feat(parser):`), `!` or footer `BREAKING CHANGE:` for breaking changes.
- SemVer: MAJOR for breaking changes, MINOR for additive features, PATCH for fixes. Tags `vX.Y.Z` immutable, version bumps in an isolated commit.
- One logical change per commit; dependency bumps and refactors in separate commits.
- Checkpoint git before any non-trivial change; a failed step is reverted and reported, never left half-done.
- Never push, never open PRs, never release or tag: the remote is the human's work.

## Toolchain and targets

- Always the latest edition (currently `edition = "2024"`), never new code on an older edition. Migrate via `cargo fix --edition` in a separate commit.
- Toolchain pinned by `rust-toolchain.toml` (components rustfmt/clippy/rust-analyzer). Never change the pin without an explicit request; pin bumps are separate maintenance commits. MSRV declared via `rust-version`.
- 64-bit targets only. Cross-compilable code: no pointer/word/page size assumptions, `usize`/`isize` for sizes and offsets, explicit fixed-size types (`u32`, `u64`) with defined endianness in wire formats. `#[cfg(target_arch)]` only for genuinely arch-specific code, always with a fallback.

## Non-negotiable gates (zero warnings, before any handover)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo doc --workspace --no-deps   # with RUSTDOCFLAGS="-D warnings"
nix flake check                   # if the flake is touched
```

- Clippy: groups `pedantic`, `complexity`, `perf`, `cargo` warn (errors under `-D warnings`), `missing_docs` warn, `multiple_crate_versions` allow with an `allowed-duplicate-crates` allowlist in clippy.toml (unavoidable transitive duplicates only).
- Never `#[allow(clippy::...)]`, never weaken the config to make it compile: fix the code instead.

## Style

- rustfmt is the only source of truth: no custom rustfmt.toml, no manual reformatting.
- `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()` forbidden in application code; allowed only in `#[cfg(test)]` and `benches/` (with justification for `expect()`).
- No `unsafe` without justification that no alternative exists; every block has a `// SAFETY:` comment and every unsafe item a `# Safety` rustdoc section.
- Errors: `thiserror` for libraries, `anyhow` only in binaries/tests. Never `String` as an error type in a public API.
- No bloat: no speculative generality, no "just in case" abstractions, no unused config options, no pass-through wrappers. Every function/trait/module has a current caller, otherwise delete it.
- No reinvented std types: `Option`, `Result`, `Duration`, `PathBuf`, `HashMap`, `Cow`; newtypes only when the domain distinction prevents real bugs.
- No premature abstraction: no single-impl traits, no generics when concrete suffices, no builder for a two-field struct, no `Arc<Mutex<...>>` "for flexibility". Abstract at the second real use.
- No compatibility shims or deprecated aliases: when an API changes, all call sites are updated in the same atomic commit.
- No dead code, unused imports or dependencies (`cargo machete`/`udeps`); no `#[allow(dead_code)]`.

## File size

- Hard cap: 500 total lines per source file (code, tests, examples, benches). At ~400 lines, plan a split by responsibility.
- Sole exception: generated files in a marked path (e.g. `src/generated/`) with a regeneration note.

## Tests

- Exhaustive, not inflated: every public function, every error path, every edge case (empty, boundary, invalid input). Table-driven rather than copy-paste.
- `#[should_panic]` sparingly; prefer asserting `Result::Err`. Unit tests in `#[cfg(test)] mod tests` (sibling file if the 500-line cap requires it), integration tests in `tests/`.
- `proptest` for invariants (parsers, serializers, arithmetic) with CI-compatible iteration counts.
- Bug fix: failing test first, then the fix.
- External dependencies (HTTP, DB, filesystem, clocks, randomness) always mocked behind traits (`HttpClient`, `Clock`...) with realistic hand-written fakes; `mockall` only if impractical. If code is untestable without a real dependency, the design is wrong.
- Deterministic tests: mocked clocks, seeded randomness, no sleeps. Real services only in integration, self-contained (`testcontainers`), gated `#[ignore]`.

## Documentation

- "Undocumented code is unfinished code": every public item has a doc comment, no exceptions, no placeholders.
- Convention: short summary line (no trailing period), blank line, details; `# Errors`, `# Panics`, `# Safety`, `# Examples` sections as applicable.
- Every public function/type has an executable `# Examples` doctest unless trivially obvious (state the reason). Intra-doc links (`[Foo]`) mandatory; broken links fail the gate.
- Docs updated in the same commit as the behavior described (rustdoc, README, `.example` files, CHANGELOG).

## Dependencies

- Justify before adding: isn't std enough? Actively maintained crate? De-facto standard? Check transitive impact (`cargo tree`); a convenience crate dragging 30 deps is rejected.
- Always latest version; staying behind requires a written reason. No `*` versions, caret-declared. No git deps except agreed patches.
- `default-features = false`, enable only what's needed. Shared versions in `[workspace.dependencies]` with `workspace = true`.
- `Cargo.lock` and `flake.lock` never committed: pinning comes from manifest constraints and inline flake refs.

## Config

- Always TOML, never YAML/JSON/INI. Fixed precedence: CLI args > environment variables > TOML file.
- Consistent names across the three sources (`--database-url` / `DATABASE_URL` / `database_url`). One config library, one resolution path (clap derive + env + TOML, or figment/config).
- Real config files never committed; the `.example` is mandatory, source of truth for the schema, maintained in the same commit as any option.

## Observability, containers, CI

- Every application exposes OpenTelemetry via OTLP (metrics, JSON `tracing` logs one line per event, never `println!`, spans on each unit of work) when the runtime allows. Telemetry lands in the same commit as the code.
- If the binary is a running service: `/metrics` Prometheus and healthchecks (`/healthz`, `/readyz`, `/startupz`) mandatory. Otherwise (CLI, game, tooling): no HTTP API exposed.
- One podman `Containerfile` per binary, rootless, `scratch`/distroless base, SIGTERM handled, with a `.containerignore`; multi-stage according to context, not systematically. No `Dockerfile`, no docker-compose, no docker in docs or scripts; docker tooling acceptable in GitHub Actions CI (better supported than podman), Containerfiles built with docker/build-push-action. Podman remains the local build tool.
- Kubernetes configuration, when requested, takes the form of a Helm chart in `deploy/`, not raw manifests. Health endpoints wired into the chart.
- GitHub Actions CI in strict sequence fmt -> clippy -> test -> build, no `continue-on-error`, cross-compile the targets. Tag `vX.Y.Z` derived from `Cargo.toml` when main is green; version bumps in an isolated commit; immutable tags. Existing steps (auto-tag, CD, cross-compile) are preserved when adding gates: complete the pipeline, don't break it.

## Repository hygiene

- `.gitignore` adapted to the language (Rust: `target/`) plus Nix artifacts systematically ignored (`result`, `result-*`, `.direnv/`).
- `flake.nix` in every repo, with at minimum the full dev environment (`nix develop`: toolchain, formatters, linters, tests).
- Never deliver placeholders: no `todo!()`, stubs, commented-out logic, TODOs. A task ends fully functional.

