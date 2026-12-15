# M0 / T02 — Gate G0 Proof Report (Box Across an Owned-Data Boundary)

- **Ticket:** [CanLikeTo/solidcraft#3](https://github.com/CanLikeTo/solidcraft/issues/3) (`[M0/T02] Prove the existing Box tool across an owned-data boundary`)
- **Canonical contract:** [CanLikeTo/solidcraft#1](https://github.com/CanLikeTo/solidcraft/issues/1) (Section 2, D02, D03, C05, C06, Gate G0)
- **Base revision:** [`42036920a1e4d5c172af88c7cedfd6acb60f2268`](https://github.com/CanLikeTo/solidcraft/commit/42036920a1e4d5c172af88c7cedfd6acb60f2268) (`origin/t01-baseline-audit`, built on `origin/main` `860ba9eb006c48153305a80a8a9628790a81f41e`)
- **Branch:** `t02-box-boundary` (accepted at commit [`d36a4694b02d26eef7ce01db5fb7ec0445601f0c`](https://github.com/CanLikeTo/solidcraft/commit/d36a4694b02d26eef7ce01db5fb7ec0445601f0c))
- **Gate G0 Status:** **Accepted (historical M0/T02 Gate G0 record)** — Gate G0 was accepted in [#3 comment 7738130185](https://github.com/CanLikeTo/solidcraft/issues/3#issuecomment-7738130185) at [`d36a4694b02d26eef7ce01db5fb7ec0445601f0c`](https://github.com/CanLikeTo/solidcraft/commit/d36a4694b02d26eef7ce01db5fb7ec0445601f0c). The sections, commands, screenshots, and traces below are preserved intact as the historical T02 evidence and are not relabelled for later milestones; see [`t03-server-lifecycle.md`](./t03-server-lifecycle.md) for M1/T03 evidence. Demonstrated Box support remains marked **G0 prototype** until broader R1 tickets pass acceptance.

---

## 1. Implementation Summary

| Concern | Location | What was implemented |
|---|---|---|
| Hosted `SolveApp` constructor seam (`G0-01`) | `crates/ui-egui/src/lib.rs` (`HostedConfig`, `SolveApp::new_hosted`, `SolveApp::construct`, `has_render_job_host`, `forms_prototype_active`) | Shares initialization with `SolveApp::new` while skipping `mark_window_thread`, implicit `CpuHost::for_platform` `"solidcraft-render"` worker spawn, `slicer_files::clean_old`, `easyprint_ui::install`, and `forms_prototype::startup` (even when `SOLIDCRAFT_FORMS_PROTOTYPE=1` is present). Leaves `Services` default/unset and keeps `apply_off_thread` / `import_cache_dir` explicit in `HostedConfig`. |
| Shared Box completion & tick helper (`G0-03`, `G0-08`) | `crates/ui-egui/src/dialogs.rs` (`refresh_refusal`, `DialogStepInput`, `DialogStepOutcome`, `step_open_dialog`, `step_dialog_lifecycle`) | Extracted Apply / `DialogComputation` / `Applying` adoption / repeat / remember / Cancel / `restore_editing` lifecycle out of `dialogs::show`. Both desktop `dialogs::show` (`respect_drawn_quality: true`) and hosted `HostedController` (`respect_drawn_quality: false`) invoke `refresh_refusal` and `step_dialog_lifecycle` directly without hidden painted egui frames or `unsafe` thread traits. |
| Owned `ToolBody` snapshot & intent-rebinding adapter (`G0-02`, `G0-04`, `G0-05`, `G0-06`) | `crates/ui-egui/src/hosted.rs` (`encode_field_segment`, `field_node_id`, `OwnedToolBody`, `HostedController`) | Enforces an explicit narrow G0 allowlist (`solid.box` create / `FeatureKind::Box` edit) **before** retiring any active epoch, touching any open draft, or invoking `SolveApp::start` / `SolveApp::edit_feature` so unsupported commands (`file.new`, `edit.undo`, etc.) and feature kinds (`Sketch`, etc.) refuse cleanly with zero side effects; snapshots `Kind::Primitive { cmd: "solid.box" }` borrowed `Field<'a>` trees into owned `solidcraft-ui-intent::Described` trees (reusing `Node`, `Intent`, `InstanceEpoch`, `Phase`); rebinds validated intents by `(InstanceEpoch, full field ancestry)` consuming each intent once; sets `CommitPolicy::OnSubmit` on text/expression fields so draft expressions remain editable across async round trips; preserves distinct `Picks::clear(role)` vs `Accessory::Removable("position")` semantics; presents optional `Point` (`SelInput`) as read-only summary + disabled `Pick in viewport` action (with reason) + enabled `Clear` action when filled; marks any unknown `Element`/`Accessory`/`Control`/`Numeric`/`Content` or custom `ToolBody` hook explicitly `ToolPresentation::Unsupported`; produces CPU display meshes via `ModelBody::mesh` with zero GPU initialization while preserving committed geometry during feature edits (`editing_state.original`). |
| Neutral shared protocol envelopes | `crates/remote-protocol/` (`solidcraft-remote-protocol`, `Class::Shared`, `TOOLKIT_FREE`) | Minimal owned envelopes (`ToolPresentation`, `DisplayBody`, `ScenePayload` with `validate()` via `cad_mesh::Mesh::buffers_within`, `ProofSnapshot`, `ProofAction`, `ProofIntentRequest`, `RefusalCode`, `IntentOutcome`, `ProofIntentReply`) reusing `solidcraft-ui-intent` and `cad-mesh`. |
| Permanent thin engine-free WASM app (`G0-07`) | `apps/solidcraft-remote-web/` (`solidcraft-remote-web`, `Class::Exempt`, registered in `xtask` `wasm_check` + `remote_web_closure_check`) | Minimal `eframe`/`egui` WASM host rendering native-generated `Described` forms via `solidcraft-ui-kit::present` and native CPU meshes via `solidcraft-viewport-egui` + `solidcraft_viewport_gpu::capture::scene_geometry`, with local `Phase::Live` coalescing, in-flight value overlay (preventing stale blur echoes during async HTTP RTT), and same-origin `./api/snapshot` + `./api/intent` proof transport. |
| Live test-only loopback HTTP/CDP proof runner (`G0-07`) | `crates/ui-egui/examples/remote_box_proof.rs` | Single native `HostedController` owner thread (`apply_off_thread: Some(Duration::ZERO)`), `tiny_http` loopback server on `127.0.0.1:0` serving the Trunk bundle + `/api/snapshot` + `/api/intent`, and headless Chromium/CDP automation clicking and typing into the real rendered controls, asserting analytic geometry/refusals/stale-epoch/history, diffing 3D viewport pixels, and emitting screenshots + `roundtrip-trace.json`. |
| Reproducible verification containers | `tools/remote-server-dev/{Dockerfile,Dockerfile.cross-amd64,Dockerfile.amd64-runtime,README.md}` | Pinned toolchain images and architecture-separated cargo target caches (`solidcraft-target-arm64`, `solidcraft-target-amd64`). |

---

## 2. Verification Environment

| Property | Observed Value |
|---|---|
| Host OS / Arch / Page size | Arch Linux `aarch64`, 16 KiB kernel page size (`getconf PAGESIZE` = `16384`) |
| Pinned toolchain (in container) | `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `cargo 1.99.1 (5f94df478 2026-08-27)`, `rustfmt 1.10.0-stable (58cf8f9c35 2026-10-13)`, `clippy 0.1.99 (58cf8f9c35 2026-10-13)` |
| WASM & browser tooling | `trunk 0.21.14`, `wasm-bindgen 0.2.129`, `Chromium 156.0.8078.149 built on Debian GNU/Linux 12 (bookworm)` |
| Native ARM64 container | `solidcraft-remote-dev:arm64` (`sha256:0aadf103ac0d672c0f80de35563eb97c5add0331697d44636273833c68b2cb59`, `arm64/linux`) |
| ARM64 → x86-64 cross-builder | `solidcraft-remote-cross:arm64` (`sha256:a118442fc67f8fd11bb0b11ba3dc003c760512476ff17bd71648a2f243cea391`, `arm64/linux`) |
| Linux x86-64 execution runtime | `solidcraft-remote-runtime:amd64` (`sha256:8139b317ef06a883ec74ca7bfc1157f836c12bc970e6bb98ba42b49054801b50`, `amd64/linux`, QEMU user-mode emulation on ARM64 host, `uname -m` = `x86_64`, `getconf PAGESIZE` = `4096`) |
| Browser rendering backend | WebGL2 (`?webgl`) — `Gl` / `ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (LLVM 16.0.0) (0x0000C0DE)), SwiftShader driver)` (`Cpu`) |

### Emulation disclosure & 16 KiB host note

- On this 16 KiB-page ARM64 host kernel, running `x86_64` `rustc` directly under QEMU user-mode segfaulted (`qemu: uncaught target signal 11`), and installing Debian's `chromium` package inside a `linux/amd64` container failed during `systemd` postinst (`systemd-machine-id-setup: error while loading shared libraries: libaudit.so.1: failed to map segment from shared object`).
- To achieve genuine **executed Linux `x86_64` functional verification** without relying on cross-compilation alone, all required `x86_64-unknown-linux-gnu` test binaries were compiled natively with pinned Rust `1.99.1` (`solidcraft-remote-cross:arm64`, separate `solidcraft-target-amd64` cache), verified as `ELF 64-bit LSB pie executable, x86-64`, and **executed inside `solidcraft-remote-runtime:amd64` (`--platform linux/amd64`, `uname -m == x86_64`)**.
- **No performance conclusions are drawn from the QEMU-emulated `x86_64` runs.**
- The live loopback HTTP + Chromium CDP proof (`remote_box_proof`) executed natively in `solidcraft-remote-dev:arm64` against the architecture-independent WASM bundle (`solidcraft-remote-web-dffb209722b655d5_bg.wasm`). Re-running `remote_box_proof` on native `x86_64` hardware/CI with `tools/remote-server-dev/Dockerfile` remains trivial when an `x86_64` runner is available.

---

## 3. Executed Checks & Native / Desktop Verification

### 3.1 Repository & Static Gates (`solidcraft-remote-dev:arm64`)

| Check | Result | Observed output summary |
|---|---|---|
| `cargo xtask layers` | **PASS** | `OK: 74 crates, no layering or solidcore seam violations.` (`solidcraft-remote-protocol` = `shared` + `TOOLKIT_FREE`; `solidcraft-remote-web` = `exempt`) |
| `cargo xtask ui-containers` | **PASS** | `ui-containers: all outer hosts use the shared API` |
| `cargo xtask ui-modules` | **PASS** | `ui-modules: toolkit-free modules, 191 in-situ surfaces` |
| `cargo xtask package-includes` | **PASS** | Exit 0 |
| `cargo xtask lists` | **PASS** | Exit 0 |
| `cargo xtask skills` | **PASS** | Exit 0 |
| `cargo xtask licences --check` | **PASS** | Exit 0 (zero copyleft dependencies; `tiny_http` is `MIT OR Apache-2.0` dev-dependency only) |
| `cargo xtask mesh-decisions` | **PASS** | Exit 0 |
| `cargo xtask app-geometry` | **PASS** | Exit 0 |
| `cargo xtask maths-copies` | **PASS** | Exit 0 |
| `cargo xtask ui-text-ids` | **PASS** | Exit 0 |
| `cargo xtask shared` | **PASS** | `shared: 24 shared crate(s) build and test on their own` (includes `solidcraft-remote-protocol`) |
| `cargo xtask wasm` | **PASS** | `wasm: solidcraft-remote-web wasm32-unknown-unknown closure verified engine-free (D02)`; `wasm: 61 crates build for wasm32-unknown-unknown` |
| `cargo xtask fmt --check` | **PASS** | `$ rustfmt --check (389 files in 16 runs)` |
| `cargo clippy --target wasm32-unknown-unknown --profile ci -p solidcraft-remote-protocol -p solidcraft-remote-web -- -D warnings` | **PASS** | Zero warnings/errors |
| `cargo clippy --profile ci -p solidcraft-remote-protocol -p solidcraft-remote-web -p solidcraft-ui-egui --all-targets -- -D warnings` | **PASS** | Zero warnings/errors |

### 3.2 Native Controller, Meshing, Off-Thread Guards & Desktop Regression (`aarch64` AND executed `x86_64` via QEMU)

Every suite below passed identically on both native `aarch64` (`solidcraft-remote-dev:arm64`) and executed `x86_64` ELF binaries (`solidcraft-remote-runtime:amd64`, QEMU `linux/amd64` functional emulation):

| Test binary / filter | Coverage | `aarch64` | `x86_64` (QEMU emulated) |
|---|---|---|---|
| `solidcraft-remote-protocol` (`2` tests) | JSON envelope round-trip + `ScenePayload::validate()` corrupt index/NaN/bounds rejection | **PASS (2/2)** | **PASS (2/2)** (`ELF 64-bit x86-64`, BuildID `b6667b40...`) |
| `solidcraft-remote-web` (`1` test) | `Phase::Live` coalescing without dropping `Phase::Commit` | **PASS (1/1)** | **PASS (1/1)** (`ELF 64-bit x86-64`, BuildID `91fb2ee6...`) |
| `hosted::tests::hosted_constructor_avoids_render_worker_and_ambient_forms_env` (default + `SOLIDCRAFT_FORMS_PROTOTYPE=1`) | `G0-01`: no implicit render worker, no ambient forms activation, explicit `apply_off_thread` | **PASS (1/1 + env 1/1)** | **PASS (1/1 + env 1/1)** (`ELF 64-bit x86-64`, BuildID `27663e12...`) |
| `hosted::tests::box_owned_roundtrip_invalid_draft_apply_edit_cancel_stale_epoch_undo_and_cpu_mesh` | `G0-02/04/05/06/08`: Box 20×10×5 → `1,000.0 mm³`, invalid `"20 +"` draft editable + Apply refused preserving exact `Session::doc` (`Arc::ptr_eq`), revision, undo/redo, and body count; edit height → 10 mm → `2,000.0 mm³`; Cancel + stale-epoch refusal; Undo (`1,000.0 mm³`), Redo (`2,000.0 mm³`); valid CPU mesh buffers with direct `mesh.positions` vertex extrema and native inspection bounds `[0,0,0]..[20,10,5]` / `[20,10,10]` | **PASS** | **PASS** |
| `hosted::tests::off_thread_apply_settles_through_hosted_tick_without_painted_frames` | `G0-03/08`: `apply_off_thread = Some(Duration::ZERO)` returns `Pending` then settles to `Applied` (`1,000.0 mm³`) purely via `ProofAction::Tick` | **PASS** | **PASS** |
| `hosted::tests::point_clear_and_removable_position_preserve_distinct_native_semantics` | `Picks::clear(role)` clears Point role without wiping placement coords; `Accessory::Removable("position")` clears `at` and reveals numeric placement fields | **PASS** | **PASS** |
| `hosted::tests::ancestry_disambiguates_same_local_field_ids_and_consumes_intent_once` | `G0-02`: full field ancestry disambiguates duplicate local IDs and consumes each intent once | **PASS** | **PASS** |
| `hosted::tests::dependent_fields_settle_on_placement_and_operation_changes` | `G0-02`: `pr_place` (`Corner` ↔ `Center`, switching `corner_X` ↔ `center_X`) and `pr_op` (`New Body` → `New Component` (`opt_4`), revealing `component_name`) | **PASS** | **PASS** |
| `hosted::tests::unknown_control_variant_marks_tool_explicitly_unsupported` + `real_dialog_with_unknown_control_variant_reports_unsupported_and_refuses_apply` | `G0-02`: synthetic `Element::Numeric` and natively seeded `solid.hole` dialog explicitly report `ToolPresentation::Unsupported` and refuse Apply (while Cancel still closes cleanly) | **PASS (2/2)** | **PASS (2/2)** |
| `hosted::tests::unsupported_open_tool_and_edit_feature_refuse_before_dispatch_preserving_state` | Pre-dispatch G0 allowlist guard: `OpenTool("file.new")`, `OpenTool("edit.undo")`, `OpenTool("solid.hole")`, and `EditFeature(sketch_id)` refuse with `UnsupportedTool` both when idle and during an active Box draft, preserving committed `Session::doc` (`Arc::ptr_eq`), revision, undo/redo history, `active_sketch == None`, draft text, and live `InstanceEpoch` | **PASS** | **PASS** |
| `dialogs::...::desktop_box_dialog_apply_edit_cancel_and_history_preserve_analytic_results` | `G0-03`: desktop egui `Harness` opens real Box dialog (`dialogs::show` → `step_dialog_lifecycle`), applies 20×10×5 (`1,000.0 mm³`), edits height → 10 (`2,000.0 mm³`), cancels edit, verifies Undo (`1,000.0 mm³`) and Redo (`2,000.0 mm³`) | **PASS** | **PASS** |
| `apply_off_thread_tests::{cancel_while_computing_applies_nothing, ok_computes_off_the_window_thread_saying_so_then_applies, ok_computing_off_the_window_thread_does_not_apply_in_the_frame_it_starts, changed_document_rejects_a_completed_result}` | Existing off-thread async/cancel/changed-document guards after extracting `step_dialog_lifecycle` | **PASS (4/4)** | **PASS (4/4)** |
| `scenarios`: `s38_view_anim_no_jump`, `s01_box_fillet_hole_shell` | Existing desktop Box open/cancel and sketch-to-solid scenarios | **PASS (2/2)** | **PASS (2/2)** (`ELF 64-bit x86-64`, BuildID `c9453583...`) |

---

## 4. Browser Boundary, WASM Dependency Closure & Bundle Identity (`G0-07`)

Verified with `cargo tree --target wasm32-unknown-unknown --prefix none --edges normal -p solidcraft-remote-web` (matching Trunk's default features and `--cargo-profile ci`) and enforced automatically in `cargo xtask wasm` via `remote_web_closure_check()`:

- **Workspace / SolidCore crates in `solidcraft-remote-web` (`wasm32-unknown-unknown`):**
  - `cad-geom`, `cad-mesh`, `cad-values`, `solidcore-numerics` (neutral value/mesh/math types only)
  - `solidcraft-color`, `solidcraft-icon-svg`, `solidcraft-look`, `solidcraft-panel-layout`, `solidcraft-remote-protocol`, `solidcraft-remote-web`, `solidcraft-space-mouse`, `solidcraft-theme`, `solidcraft-ui-intent`, `solidcraft-ui-kit`, `solidcraft-ui-registry`, `solidcraft-ui-text`, `solidcraft-viewport`, `solidcraft-viewport-egui`, `solidcraft-viewport-gpu`
- **Confirmed excluded (D02):** `solidcraft-ui-egui`, `solidcraft-engine`, `solidcraft-engine-app`, `solidcraft-engine-cam`, `solidcraft-doc`, `solidcraft-io`, `solidcraft-sketch`, `solidcraft-kernel`, `solidcraft-kernel-api`, `solidcraft-kernel-services`, `solidcraft-kernel-solidcore`, `solidcraft-smlib`, `solidcore`, `solidcore-kernel`, `solidcore-ops`, `solidcore-tess`, `solidcore-step`, `solidcore-cadir`, `craft-script`, `craft-plugin-wasm`.

### Tested Trunk bundle (`trunk build --cargo-profile ci --public-url ./`)

| File | Size | SHA-256 |
|---|---|---|
| `index.html` | 1,463 bytes | `605b31a10bc7b28f29b90171cc2ff4bf90db8caf04260c55dbe2e36e0bfd90f1` |
| `solidcraft-remote-web-dffb209722b655d5.js` | 161,994 bytes | `0339b0fbe18062b5ae620c0c06eaecf6a2ccac196e39cecb31774cbeb0747164` |
| `solidcraft-remote-web-dffb209722b655d5_bg.wasm` | 17,147,951 bytes | `8d9effd0633f0501094dfa7e08cffde4934d4945612d7ae868c50bc771ce8f82` |

---

## 5. Live Loopback HTTP + Chromium CDP Round-Trip Evidence

Full machine-readable trace: [`evidence/t02/roundtrip-trace.json`](./evidence/t02/roundtrip-trace.json) (20 events, `remote_box_proof` exit 0).

### 5.1 Condensed Wire Trace (Browser Action → Native Outcome → Settled State)

| Seq | Endpoint | Browser-emitted Action / Intent | Native Outcome | `rev` | `scene_id` | Bodies | Volume (mm³) | Tool state |
|---:|---|---|---|---:|---:|---:|---:|---|
| 1 | `GET /api/snapshot` | Initial load | — | 1 | 1 | 0 | 0.0 | `none` |
| 2 | `POST /api/intent` | `open_tool("solid.box")` (click **New Box**) | `updated` | 1 | 1 | 0 | 0.0 | `supported` (epoch 3) |
| 3 | `POST /api/intent` | `ui_intent` `tool_panel/fields/length` = `"20"` | `updated` | 1 | 1 | 0 | 0.0 | `supported` (epoch 3) |
| 4 | `POST /api/intent` | `ui_intent` `tool_panel/fields/width` = `"10"` | `updated` | 1 | 1 | 0 | 0.0 | `supported` (epoch 3) |
| 5 | `POST /api/intent` | `ui_intent` `tool_panel/fields/height` = `"20 +"` | `updated` | 1 | 1 | 0 | 0.0 | `supported` (epoch 3) |
| 6–7 | `POST /api/intent` | `activate(tool_panel/actions/ok)` → `tick` | `pending` → `refused(apply_refused)` (`height: expression: unexpected end of expression`) | 1 | 1 | 0 | 0.0 | `supported` (epoch 3, draft intact) |
| 8 | `POST /api/intent` | `ui_intent` `tool_panel/fields/height` = `"5"` | `updated` | 1 | 1 | 0 | 0.0 | `supported` (epoch 3) |
| 9–10 | `POST /api/intent` | `activate(tool_panel/actions/ok)` → `tick` | `pending` → `applied` | 3 | 2 | 1 | **1000.0** | `none` |
| 11 | `POST /api/intent` | `edit_feature(1)` (click **Edit Box**) | `updated` | 3 | 3 | 1 | 1000.0 | `supported` (epoch 4) |
| 12 | `POST /api/intent` | `ui_intent` `tool_panel/fields/height` = `"10"` | `updated` | 3 | 3 | 1 | 1000.0 | `supported` (epoch 4) |
| 13–14 | `POST /api/intent` | `activate(tool_panel/actions/ok)` → `tick` | `pending` → `applied` | 6 | 4 | 1 | **2000.0** | `none` |
| 15–16 | `POST /api/intent` | `edit_feature(1)` → `height` = `"50"` | `updated` | 6 | 5 | 1 | 2000.0 | `supported` (epoch 5) |
| 17 | `POST /api/intent` | `activate(tool_panel/actions/cancel)` (epoch 5) | `cancelled` | 8 | 6 | 1 | **2000.0** | `none` |
| 18 | `POST /api/intent` | Late `activate(tool_panel/actions/ok)` carrying cancelled epoch 5 | `refused(stale_tool_epoch)` | 8 | 6 | 1 | **2000.0** | `none` |
| 19 | `POST /api/intent` | `undo` (click **Undo**) | `applied` | 9 | 7 | 1 | **1000.0** | `none` |
| 20 | `POST /api/intent` | `redo` (click **Redo**) | `applied` | 10 | 8 | 1 | **2000.0** | `none` |

### 5.2 Visually Inspected Screenshots & 3D Viewport Pixel Diffs

Quantitative 3D viewport pixel differences (measured strictly inside `remote:viewport` `[340, 44, 940×756]`):
- `01-box-open.png` vs `03-box-applied-20x10x5.png`: **179,789** changed pixels (empty grid → shaded 20 × 10 × 5 mm Box)
- `03-box-applied-20x10x5.png` vs `04-box-edited-20x10x10.png`: **95,860** changed pixels (height 5 mm → 10 mm)
- `04-box-edited-20x10x10.png` vs `05-after-undo-1000mm3.png`: **95,860** changed pixels (Undo restores exact 20 × 10 × 5 mm Box)

| Screenshot | Verified contents |
|---|---|
| [`01-box-open.png`](./evidence/t02/01-box-open.png) | Native-generated `solid.box` form rendered via `solidcraft-ui-kit::present` (`Point: None` + disabled `Pick in viewport`, `Length/Width/Height`, `Corner/Center`, `X/Y/Z`, `New Body`, `Body Name`, `OK`/`Cancel`) beside grounded 3D reference grid. |
| [`02-invalid-draft-refused.png`](./evidence/t02/02-invalid-draft-refused.png) | `Length=20`, `Width=10`, invalid `Height=20 +` retained editable in form with native `ApplyRefused` error notice; `Bodies: 0 \| Volume: 0.0 mm³ \| Rev: 1`. |
| [`03-box-applied-20x10x5.png`](./evidence/t02/03-box-applied-20x10x5.png) | Shaded 20 × 10 × 5 mm CPU-meshed Box rendered in `solidcraft-viewport-egui`; `Bodies: 1 \| Volume: 1000.0 mm³ \| Rev: 3`. |
| [`04-box-edited-20x10x10.png`](./evidence/t02/04-box-edited-20x10x10.png) | Updated taller 20 × 10 × 10 mm Box rendered after live edit; `Bodies: 1 \| Volume: 2000.0 mm³ \| Rev: 6`. |
| [`05-after-undo-1000mm3.png`](./evidence/t02/05-after-undo-1000mm3.png) | Exact 20 × 10 × 5 mm Box restored after Undo (`Bodies: 1 \| Volume: 1000.0 mm³ \| Rev: 9`, monotonic revision, `Redo` enabled). |

---

## 6. Explicit Limitations & Remaining Work (Post-G0)

- **G0 prototype status only:** Only `solid.box` create/edit variants exercised above are demonstrated as a **G0 prototype**. Full R1 capability remains pending T03–T12.
- **No viewport picking in G0:** Box's `Point` slot (`SelInput`) is explicitly read-only + clearable (`Pick in viewport` visibly disabled with reason); interactive 3D picking and opaque entity-reference resolution belong to T05/T09.
- **Fixed fitted camera in G0:** Camera orbit/pan/zoom extraction from `navigation::handle` and the full browser-backend/asset-embedding viewer belong to T06.
- **Test-only loopback bridge:** `remote_box_proof` uses `tiny_http` on `127.0.0.1:0` with no authentication, writer lease, operation sequence ledger, workspace confinement, or Save/STEP IO (T03, T04, T08, T10, T11, T12).
- **Non-Box tools explicitly unsupported:** Dialogs emitting unsupported `Element`/`Accessory`/`Control`/`Numeric`/`Content` variants or custom `ToolBody` hooks (verified with `solid.hole`) report `ToolPresentation::Unsupported` and refuse Apply until generalized in T07/T13+.
- **Native `x86_64` Chromium run:** Native `x86_64` controller/meshing/desktop/scenario binaries executed under QEMU `linux/amd64` emulation; live Chromium CDP execution ran on `solidcraft-remote-dev:arm64` because Debian `amd64` `chromium` pulls `systemd` (`libaudit.so.1` fails under QEMU on 16 KiB ARM64 host kernels). Running `remote_box_proof` on native `x86_64` hardware/CI is recommended when a native `x86_64` runner is provisioned.
- **Upstream PR `#31874` overlap:** T02 was built directly on the accepted T01 baseline (`42036920a1`) without waiting on unmerged upstream PR `tangency-labs/solidcraft#31874`. If `#31874` lands upstream later, reconcile `crates/ui-egui/src/hosted.rs` (`OwnedToolBody`) with any upstream `tool_form/adapter.rs` during T07.
