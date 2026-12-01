# Blaze desktop Bevy build failures

**Investigation date:** 2026-11-03. Read-only investigation; no application code, manifests, or build targets were changed.

## Recommendation

For now, keep Cargo as the desktop app's build path and use the existing Blaze target for `airjedi-agent` when headless fusion work is useful. This is the least-invasive way to move forward: it avoids changing the desktop dependency graph or Bevy behavior. It does not make the desktop app build with Blaze.

Trying Blaze v0.20261030.1 in an isolated install is a reasonable diagnostic, but its release notes do not document fixes for either failure. The egui failure has a plausible dependency/API workaround; the Bevy coroutine failure has no simple application-level or currently-unused-feature switch.

## Locked project context

- The root package is `airjedi_bevy`; its Bevy requirement is `0.19` with default features plus `jpeg`. Root default features are `brp` and `thin-client`. The lockfile resolves `bevy` and `bevy_asset` to **0.19.0**, `bevy_egui` to **0.40.1**, `egui`, `epaint`, and `egui_kittest` to **0.34.3**, and `bevy-inspector-egui` to **0.37.0** (`Cargo.toml`, `Cargo.lock`). `egui-aesthetix` is pinned to the `dependabot/cargo/egui-0.34.3` branch at commit `1a1986b`.
- The active desktop feature graph includes Bevy's `bevy_asset` default and `multi_threaded` features, but not `asset_processor`. `src/main.rs` installs `DefaultPlugins` without an `AssetPlugin` override. Bevy 0.19 defaults `AssetPlugin` to `AssetMode::Unprocessed`; its processor is off by default unless the `asset_processor` feature or `use_asset_processor_override` enables it.
- The separate `airjedi-agent` package uses Bevy with `default-features = false` and only `std`, `bevy_state`, and `bevy_log`; its locked feature graph does not include `bevy_asset` or egui. The existing `make build-agent-blaze` target builds only that package.

## Findings

### 1. `f64 -> f32` through egui

The locked egui 0.34.3 `epaint::Stroke::new` and `PathStroke::new` accept `width: impl Into<f32>` and then call `width.into()`. Blaze reporting `<f64 as Into<f32>>::into` is consistent with a literal or expression being resolved as `f64` at one of these generic call sites; it is not proof that AirJedi contains an invalid Rust conversion, since the full trace is needed to identify the instantiation and Cargo is the correctness check. AirJedi has many `egui::Stroke::new(...)` UI call sites, so this is a strong match.

This API was changed upstream: egui PR [#8194](https://github.com/emilk/egui/pull/8194) removes `impl Into<f32>` arguments; in egui 0.35, `Stroke::new` and `PathStroke::new` take `f32` directly. A targeted `1.0_f32`-style annotation at the specific AirJedi call sites is a small, semantics-preserving experiment if those call sites are named in the trace. It will not necessarily remove conversions instantiated inside dependency code.

A coordinated dependency update is plausible: [bevy_egui 0.41.0](https://github.com/vladbat00/bevy_egui/releases/tag/v0.41.0) still targets Bevy 0.19 and upgrades to egui 0.35. But it is not a one-line update here: locked `bevy-inspector-egui 0.37.0` depends on `bevy_egui 0.40` and egui 0.34; the `egui-aesthetix` git branch requires egui 0.34.3; and the app's `egui_kittest` dev dependency is 0.34. Keeping old and new integrations together risks duplicate egui types and incompatibilities. Upgrade this set together only if pursuing a maintained desktop-Blaze path.

Primary sources: [egui 0.34.3 `stroke.rs`](https://github.com/emilk/egui/blob/0.34.3/crates/epaint/src/stroke.rs), [egui 0.35.0 `stroke.rs`](https://github.com/emilk/egui/blob/0.35.0/crates/epaint/src/stroke.rs), [egui PR #8194](https://github.com/emilk/egui/pull/8194), [bevy_egui 0.41.0 manifest](https://github.com/vladbat00/bevy_egui/blob/v0.41.0/Cargo.toml), and [the pinned egui-aesthetix manifest](https://github.com/thebashpotato/egui-aesthetix/blob/dependabot/cargo/egui-0.34.3/Cargo.toml).

### 2. Bevy async-coroutine layout in `AssetProcessor::start`

Bevy 0.19's `AssetProcessor::start` passes an `async move` block containing multiple awaits to `IoTaskPool::spawn`; the reported coroutine-layout error is in this upstream Bevy implementation, not in an AirJedi async function. Blaze's own issue [#939](https://github.com/indexable-inc/blaze/issues/939) documents a separate `layout of Coroutine(...): Unknown` refusal while building SQLx, showing this is a known kind of Blaze front-end limitation. It does not prove the AirJedi case has the same internal cause. Blaze's earlier Bevy issue [#98](https://github.com/indexable-inc/blaze/issues/98) also recorded coroutine-layout refusals in a Bevy build.

The `asset_processor` Cargo feature is already off in this workspace. Turning it off again, or setting `use_asset_processor_override: Some(false)`, does not remove Bevy's `AssetProcessor` implementation or its reference from `AssetPlugin::build`; Bevy's code retains an override path. The app uses the default unprocessed mode, so this processor is not needed at runtime, but Blaze still reports that it must lay out the reachable function. A local Bevy patch that removes/gates that path could unblock Blaze, but it is a maintained dependency fork and can silently remove future processed-asset support. It is not the low-maintenance fix.

Primary sources: [Bevy 0.19 AssetPlugin and AssetMode](https://github.com/bevyengine/bevy/blob/v0.19.0/crates/bevy_asset/src/lib.rs), [Bevy 0.19 `AssetProcessor::start`](https://github.com/bevyengine/bevy/blob/v0.19.0/crates/bevy_asset/src/processor/mod.rs), and [Bevy 0.19 asset feature manifest](https://github.com/bevyengine/bevy/blob/v0.19.0/crates/bevy_asset/Cargo.toml).

## Options and limits

- **Newer Blaze:** As of this investigation, the newest GitHub release is the prerelease [v0.20261030.1](https://github.com/indexable-inc/blaze/releases/tag/v0.20261030.1). Its changes after v0.20261029.7 concern other codegen/cache and build-script work; neither it nor [v0.20261029.7](https://github.com/indexable-inc/blaze/releases/tag/v0.20261029.7) documents an egui `Into<f32>` or Bevy coroutine-layout fix. Trying it is speculative, not a fix established by release history.
- **Backend or Cargo fallback:** These are Blaze front-end/type/layout diagnostics. A different codegen backend would not address the unsupported type/layout, and Blaze v2 explicitly says it does not hand failed units to Cargo. Cargo remains the authoritative path for the desktop app ([Blaze Cargo compatibility docs](https://github.com/indexable-inc/blaze/blob/main/docs/cargo.md#blaze-never-builds-with-cargo)).
- **Headless target:** `airjedi-agent` is already isolated from egui and Bevy assets and has its own Blaze Make targets. It is the least invasive option, but it does not render or validate the desktop UI.

## Small validation plan

1. In a separate Blaze install/home, run the same locked desktop command with v0.20261030.1 and capture all refusals (`blaze build --locked -p airjedi_bevy --refused all`). Do not assume the version change fixes either issue.
2. If the egui trace confirms `Stroke::new`/`PathStroke::new` literal call sites, test only those call sites with explicit `f32` literals in a disposable worktree. If dependency-internal errors remain, revert that experiment and consider a coordinated egui 0.35 dependency migration rather than a single-crate bump.
3. Keep desktop validation on `cargo check --locked -p airjedi_bevy` / `cargo run`; validate Blaze only with the existing `make build-agent-blaze` target. If the processor coroutine still blocks desktop Blaze, file the complete trace and a minimal Bevy 0.19 repro upstream rather than patching Bevy in the app.
