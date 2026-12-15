# AGENTS.md

This file provides guidance to coding agents, including Claude Code (through the `CLAUDE.md` symlink), when working with code in this repository.

## Project Structure & Module Organization

This repository is a Rust workspace. `crates/sans-app/` builds the native `sans` touchscreen executable; `crates/sans-core/` owns Machine policy, configuration, the controller and camera code. `crates/sans-odrive/` is the ODrive lift-axis link and depends on no workspace crate. `crates/sans-lift/` is the lift axis, lift operations and cross-board Stop behind one type, `LiftAxis`, and depends only on `sans-odrive`. `crates/sans-monospace/` is the Monospace client and depends on no workspace crate; `sans-core` does not depend on it, and `sans-app` composes it behind the controller's `MachineBoard` trait. Standalone diagnostics live in `crates/sans-diag/src/bin/`. Legacy server, worker, CLI, shared-types, and processing directories (`sans-ctrl/`, `sans-server/`, `sans-worker/`, `sans-core/sans-processing/`, `sans-core/sans-types/`) are excluded from the production workspace; leave them untouched unless an issue asks for them. Integration tests belong in each active crate's `tests/` directory; hardware measurements and raw CSV evidence belong in `crates/sans-core/test-results/`. The ODrive endpoint capture and reconstructed descriptor are fixtures of the link and live in `crates/sans-odrive/fixtures/`.

`docs/plan/sans.md` predates the ODrive migration: wherever it describes the Ligature ESP32 G-code board, the code and `README.md` win. The lift axis is now a stock MKS ODrive Mini, and the motion policy Ligature used to own lives in `crates/sans-lift/`.

## Architecture

- **Crates and the dependency rule.** Device crates such as `sans-odrive` depend on no workspace crate and never see the Machine profile; they take plain values and check only the structural rules their own code relies on (ADR 0002). `sans-lift` depends only on `sans-odrive` and likewise takes plain values. `sans-core` depends on the crates it adapts (today `sans-odrive` and `sans-lift`), and `sans-app` and `sans-diag` depend on `sans-core` plus each crate whose types they name. `sans-core` re-exports no type from those crates, so import link types from `sans_odrive` and lift-axis and Stop types from `sans_lift`. A test stand-in sits behind a `test-support` feature on the crate that owns the real thing and is enabled from dev-dependencies.
- **Controller thread.** `sans_core::bootstrap` spawns one controller thread (`crates/sans-core/src/controller.rs`) that owns all authoritative Machine state and device adapters. The `egui` UI in `sans-app` sends `ControllerIntent`s and renders `ControllerSnapshot`s; it holds no machine policy. The intent set is closed. `Home` is its only motion intent and needs the operator's explicit consent; there is no arm, move or raw clear-error intent. Fresh native homed/encoder evidence satisfies Position trust without a host-observed Home; Home remains available from Idle. The workflow (Home consent, Idle, page width, Ready, Scan session) lives in `crates/sans-core/src/controller/workflow.rs`; screens, the status LED and the physical button are projections of it. The automatic Capture cycle is a sans-I/O core in `crates/sans-core/src/controller/cycle.rs` that the controller drives with explicit time; the Machine thread writes its Page records and `scan.jsonl` through `crates/sans-core/src/controller/persist.rs`.
- **Device seams.** `MachineFactory` and `ControllerMachine` are the controller's hardware boundary. `crates/sans-app/src/main.rs` composes the production factory (V4L2 cameras on Linux, Monospace serial board, ODrive USB opener); tests substitute fakes from `<crate>/tests/support/`. V4L2 camera code is `#[cfg(target_os = "linux")]`, so camera capture code only compiles and runs on Linux.
- **Two boards.** The Monospace Arduino (`crates/sans-monospace/`) speaks a line-oriented text protocol over serial and drives vacuum, flutter fan, turn blower, lights and the pressure sensor. The ODrive Mini (`crates/sans-odrive/`) drives the lift axis over native Fibre USB.
- **Sans-I/O cores, thin thread shells.** `sans_odrive::LinkEngine` and `sans_lift::LiftAxis` have no threads, no USB and no clock: callers feed them inputs plus the current time and receive packets, events and wake-up deadlines. Every `LiftAxis` entry settles before it returns (its own work, then passed deadlines, then the Stop judgement), and its events leave in one ordered queue. The runner in `crates/sans-odrive/src/runner.rs` wraps the engine in engine, reader and writer threads; `crates/sans-odrive/src/usb.rs` is the `nusb` transport. Put new protocol or motion behaviour in the deterministic core and test it with explicit time. The fake Fibre board, `sans_odrive::fake_fibre` in `crates/sans-odrive/src/fake_fibre.rs`, is behind the crate's `test-support` feature and serves the reconstructed descriptor in `crates/sans-odrive/fixtures/`; every crate that tests against the link uses it, with the fixture link values in `sans_odrive::fixture`. The lift axis asks board-state questions through `TelemetryValues` predicates; the protocol constants stay private to `sans-odrive`.
- **Lift-axis write discipline.** `LinkEngine` itself makes the connection gate's writes: it commands the axis idle and writes no limits, so the ODrive's own velocity, acceleration and current limits apply; it reads the board's current limit and deceleration into the discovery record. `spawn_link` returns a cloneable `LinkHandle`, which only reconnects and reads samples, and one `LinkWriter`, which is not cloneable and holds `submit` and the ticket counter. The writer moves into `LiftAxis`, so after the gate `LiftAxis` is the only code that submits `LinkCommand`s on its link; requesting a reconnect through the handle is allowed. Urgent commands (cancel, Stop, disarm) overtake queued ordinary ones. Every write the engine accepts from callers is a named typed command; it exposes no raw read or write. `LiftAxis` reaches Monospace `ALL OFF` only through a closure each entry borrows; on Stop it submits the urgent Disarm first and calls `ALL OFF` at most once per Stop attempt. The application asks the controller's `LiftAxis` for Home, Stop and Clear Stop, and the controller calls it for Arm, Touchdown, page-turn legs and routine cancel when the Capture cycle core asks for them.
- **Machine profile.** `crates/sans-core/src/config.rs` embeds `sans.example.toml` as the first-start template (`include_str!`), so a schema change edits both, and a breaking change bumps `SCHEMA_VERSION`. The `MAX_*` constants there are immutable software ceilings; profile values may only lower them. `config.rs` keeps every operator-facing rule and message; `crates/sans-core/src/device_values.rs` is the one module that maps the validated profile into device-crate values, such as `sans_odrive::LinkSettings` and `sans_lift::LiftSettings`, so a schema change edits it too.
- **App as library.** `crates/sans-app/src/lib.rs` holds the application and screens so `egui_kittest` tests drive the same app headlessly; `main.rs` only parses arguments and bootstraps. `crates/sans-app/src/screen.rs` documents the layout contract every screen follows: anything the operator depends on goes in the fixed action bar, with Stop first.

## Build, Test, and Development Commands

- `cargo build --workspace` builds every active workspace crate.
- `cargo test --workspace` runs unit and integration tests. CI adds `--locked` and also runs `cross test` for aarch64.
- `cargo test -p sans-odrive --test odrive_link` runs one integration-test file; append a test-name filter to run a single test.
- `cargo fmt --all -- --check` checks formatting without rewriting files.
- `cargo clippy --workspace --all-targets -- -D warnings` treats lint findings as failures.
- `SANS_SCREENSHOT_DIR=<dir> cargo test -p sans --test screenshots` writes headless fixture renders as PNGs, for example for PR screenshots.
- `cargo run -p sans` starts the native application with the normal user Machine profile; use `-- --config <path>` for an explicit profile. Pass verbosity after Cargo's `--`, as in `cargo run -p sans -- -v`, `-- -vv` or `-- -vvv`, to log operator operations, then board commands, then ODrive reads to stderr. Errors and warnings log by default; `RUST_LOG` adds directives on top, and can lower a module it names.
- `cross build --target aarch64-unknown-linux-gnu` mirrors the 64-bit Raspberry Pi 4+ target used by CI.
- `scripts/pi-run [--bin sans|hw_diag|lift_diag] [--binary <path>] [--env NAME=VALUE]... <host> [-- <sans-arg>...]` builds the release binary with `cross` unless `--binary` supplies one, uploads it to `~/.local/bin/<name>-dev` on the Pi, and runs it there over SSH. Sans uses the touchscreen; diagnostics use the SSH terminal. `crates/sans-app/tests/pi_run.rs` tests it with fake `cross` and `ssh` on `PATH`. Agents must not run it against a real Pi: like `hw_diag`, it drives real hardware and needs a supervised session.

Run `cargo run -p sans-diag --bin hw_diag -- --port /dev/ttyACM0` only during supervised hardware testing while the `sans` application is stopped. It opens a real serial device and can energize vacuum, flutter fan, turn blower, and light relays.

## Coding Style & Naming Conventions

Use standard `rustfmt` output and four-space indentation. Name modules, functions, and files with `snake_case`; types and traits with `UpperCamelCase`; constants with `SCREAMING_SNAKE_CASE`. Keep public APIs documented with `///` comments and module-level intent in `//!` comments. Prefer typed protocol methods in `sans-monospace` over duplicating raw serial commands.

## Testing Guidelines

Place focused unit tests beside code in `#[cfg(test)]` modules and cross-module tests under `<crate>/tests/`. Use descriptive `snake_case` test names such as `classifies_malformed`. There is no configured coverage threshold; add regression tests for protocol parsing and other deterministic behavior. Record physical observations separately from automated test results. The `sans` pixel proofs need a wgpu renderer (Metal on macOS, lavapipe on Linux). They skip with a printed notice when no adapter exists; set `SANS_REQUIRE_PIXEL_PROOF=1` wherever a skip must count as a failure. Headless fixture renders are automated evidence, not target-screen evidence.

## Hardware Design Principles

Treat Sans as a hackerspace machine: favor direct, simple, inspectable controls over commercial-style access control. Preserve safety through explicit motion commands, zero-PWM stop behavior, applicable soft limits, and supervised physical testing. Keep automated, component-level, and assembled-machine evidence distinct.

Sans uses the ODrive factory firmware and never calls save, erase, reboot or DFU. The board's stored limits are the electrical and motion ceilings. Touchdown temporarily selects torque/passthrough control, applies the requested press current and enables the firmware current-mode velocity limiter at or below the board's controller velocity limit. These writes belong to the named typed `BeginTorquePress` command; Move, Arm and Home restore position/trapezoidal control before motion. Stop sends idle immediately and retires staged writes. The press current remains for lift-away, then the next motion restores the board's current limit. Once the axis reads idle, as after a Stop, the typed `RestoreLimits` command writes back the velocity limit, limiter and current limit a Touchdown changed, so a restart never reads them as the board's own. Exit sends it too, unless a lift operation or live Touchdown hold is still running; lift operations are `Busy` while it is in flight. Fake-Fibre tests demonstrate host behaviour against upstream `fw-v0.5.1` semantics; supervised vendor-board validation is tracked in #60.

## Commit & Pull Request Guidelines

Use Conventional Commits for every Jujutsu change description and Git commit message, for example `feat(scope): add ...` or `docs: update ...`. Keep each change focused and inspect it with `jj status` and `jj diff`. Pull requests should explain behavior and risk, link the relevant issue, list commands run, and call out hardware validation separately. Include screenshots for touchscreen presentation changes and attach representative logs or CSVs when hardware behavior changes.

## Agent skills

### Issue tracker

Issues and specs are tracked in this repository's GitHub Issues. See `docs/agents/issue-tracker.md`.

### Triage labels

Use the canonical triage labels `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, and `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

This repository uses a single-context domain-doc layout. See `docs/agents/domain.md`.
