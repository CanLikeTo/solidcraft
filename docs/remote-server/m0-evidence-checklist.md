# M0 / G0 Evidence Checklist

- **Audited source commit:** [`860ba9eb006c48153305a80a8a9628790a81f41e`](https://github.com/CanLikeTo/solidcraft/tree/860ba9eb006c48153305a80a8a9628790a81f41e)
- **Canonical contract:** [CanLikeTo/solidcraft#1](https://github.com/CanLikeTo/solidcraft/issues/1) (Section 2, Section 4, Section 5, Section 7)
- **Tickets:** [T01 / #2](https://github.com/CanLikeTo/solidcraft/issues/2) (this audit), [T02 / #3](https://github.com/CanLikeTo/solidcraft/issues/3) (G0 gate owner)
- **Overall G0 Gate Status:** **Not passed** — T01 establishes the audited baseline and proof questions only; T02 owns the G0 feasibility proof.

---

## Status Legend

- **Established by source inspection** — Verified directly in the audited checkout at `860ba9eb006c48153305a80a8a9628790a81f41e` with pinned permalinks.
- **Verified by an executed baseline check** — Executed in `/home/rael/solidcraft-t01` with command, exit code, and result recorded in [`t01-baseline.md`](./t01-baseline.md).
- **Selected for proof in T02** — Required observable outcome or test owned by [T02 / #3](https://github.com/CanLikeTo/solidcraft/issues/3) to pass Gate G0.
- **Blocked or unresolved** — Open environmental blocker or external upstream movement requiring explicit handling before/during T02.

---

## 1. T01 Audit Baseline Items

| # | Item | Status | Evidence / Notes |
|---|---|---|---|
| M0-01 | Audited checkout pinned to fork head `860ba9eb006c48153305a80a8a9628790a81f41e` on clean worktree `t01-baseline-audit` | Verified by an executed baseline check | Separate worktree `/home/rael/solidcraft-t01`; original `/home/rael/solidcraft` checkout untouched. |
| M0-02 | Live `AGENTS.md` router and 9 applicable skills read and summarized | Established by source inspection | See [`t01-baseline.md §2`](./t01-baseline.md#2-repository-governance-and-upstream-awareness). |
| M0-03 | Related open upstream issues/PRs inspected read-only without posting | Established by source inspection | Notable: upstream PR `#31874` (open tool-panel `ui-intent` adapter), PR `#28982`/`#19199` (`solidcraft-cli serve`), issues `#32460`/`#32463` (`ahead_for` batch/checkpoint freezes). |
| M0-04 | Listed repository `xtask` checks (layers, package includes, UI containers/modules, licences, assets, icons, lists, skills, geometry seams, formatting) | Verified by an executed baseline check | The **14 listed repository `xtask` checks** passed (`EXIT=0`): `layers` (72 crates), `package-includes`, `ui-containers`, `ui-modules`, `lists`, `skills`, `licences --check`, `mesh-decisions`, `app-geometry`, `maths-copies`, `ui-text-ids`, `assets`, `icons`, `fmt --check`. Remaining `xtask ci` steps (`shared`, `clippy -D warnings`, full workspace tests, `wasm`, `web-offline-test` per [`xtask/src/ci.rs#L274-L326`](https://github.com/CanLikeTo/solidcraft/blob/860ba9eb006c48153305a80a8a9628790a81f41e/xtask/src/ci.rs#L274-L326)) were not run or were blocked on this host. |
| M0-05 | `solidcraft-ui-intent` and `solidcraft-io` (`vfs`, `safe_write`, `limits`) unit baselines | Verified by an executed baseline check | `solidcraft-ui-intent`: 51 passed, 0 failed. `solidcraft-io` (`vfs::`, `safe_write::`, `limits::`): 77 passed, 0 failed, 1 ignored. |
| M0-06 | STEP analytic conformance fixture baseline (`washer.step`, `cylinder.step`, etc.) | Verified by an executed baseline check | `step_conformance_parts_read_back_their_exact_shape` passed (`1 passed`, 17 CC0 parts checked in 6.60 s). |
| M0-07 | Native CLI build, R1/R2 analytic fixture recipes, `#32454` checkpoint-ahead test, and desktop crate check | Verified by an executed baseline check | `solidcraft-cli` built (`EXIT=0`); both deterministic R1 Box and R2 Sketch-to-Extrude recipes passed under `solidcraft-cli run - --param-check strict --results` (`1,000.0` ↔ `2,000.0 mm³`, R2 `dof = 0`); `history_off_thread_tests::a_checkpoint_restored_by_an_agent_is_computed_ahead` passed (`1 passed`, 0.46 s); `cargo check --locked --profile ci -p solidcraft` passed (`EXIT=0`). |
| M0-08 | `SolveApp::new` constructor effects & `Services` classified | Established by source inspection | Five non-table calls classified by actual behaviour: unconditional native worker spawn (`CpuHost::for_platform`), ambient disk cleanup (`slicer_files::clean_old`), no-op when service unset (`easyprint_ui::install`), env-gated prototype (`forms_prototype::startup`), and thread-local scheduling flag (`mark_window_thread`). Hosted constructor policy defined by no window/GPU init and no unintended desktop/ambient effects. |
| M0-09 | Fork-baseline audit of `Session::ahead_for`, `control_job`, and prepared-command adoption (`d26e4ad514`) | Established by source inspection | `Work::Ahead` warms `KeptResults` and replays on owner thread (with open upstream caveats `#32460`/`#32463`). `DialogComputation` + `compute_commands` / `accept_commands` is bounded for the Box proof (T02) and then assessed per modelling-tool family (T13+), distinguishing model adoption (`accept_commands`) from post-adoption `command_completed` failures (`dialogs.rs#L1140-L1163`) and preserving action-specific history/file semantics (`Session::scratch`). |
| M0-10 | Exact Box fields, preview, Apply/Cancel, rollback, and undo-grouping paths named | Established by source inspection | `Kind::Primitive { cmd: "solid.box" }` (`dialogs.rs`, `dialogs_dense.rs`, `primitive_placement.rs`); `Dialog::previews() == true`; Apply/Applying orchestration currently inline in `dialogs::show`. |
| M0-11 | Exact CPU meshing & kernel-free viewport crate boundary verified | Established by source inspection | `ModelBody::mesh` / `plan_mesh_at` / `warm_display_at` run on CPU with zero GPU; `solidcraft-viewport`, `viewport-gpu`, `viewport-egui`, `ui-kit`, `look`, `theme`, `ui-intent`, `ui-text` carry zero `engine`/`doc`/`sketch`/`kernel`/`solidcore` dependencies. |
| M0-12 | `navigation::handle` coupling & extraction seam mapped | Established by source inspection | Coupled to `SolveApp` and `solidcraft-kernel::points`; `solidcraft-viewport::Camera` and `WebWheelGestures` are already reusable; gesture core extraction belongs to T06. |
| M0-13 | Workspace IO confinement, atomic writes, locks, recovery, and unsupported content audited | Established by source inspection | `vfs::PathScope` + `safe_write::write_design_atomic` reusable; single-writer workspace process lock and recovery provenance sidecar (C08) are net-new in T03/T11; linked designs, `plugin_data`/`plugin_screens`, and scripts identified for pre-eval refusal in T10. |
| M0-14 | Proposed Section 4 crate/path names confirmed against `xtask/src/layers.rs` & `wasm_check` | Established by source inspection | `apps/solidcraft/src/serve/`, `crates/remote-protocol/` (`Class::Shared` + `TOOLKIT_FREE`), and `apps/solidcraft-remote-web/` (`Class::Exempt` + `wasm_check` + dependency-closure check) confirmed. |
| M0-15 | R1/R2 capability matrix and fixture manifest completed; C10 assessed as provisional defaults | Established by source inspection | [`capability-matrix.md`](./capability-matrix.md) and [`t01-baseline.md §5–§6`](./t01-baseline.md#5-selected-test-fixtures). |

---

## 2. Environmental Blockers and Open Questions (Not Resolved in T01)

| # | Blocker / Unresolved Item | Status | Specific Reason & Impact |
|---|---|---|---|
| B-01 | `wasm32-unknown-unknown` target & `trunk` unavailable on audit host | Blocked or unresolved | Audit host runs Arch Linux `aarch64` with system `rustc 1.100.1` (no `rustup`, no `wasm32-unknown-unknown` stdlib, no `trunk`, no `wasm-bindgen`). `cargo xtask wasm` failed with `E0463: can't find crate for core`. **T02 requires a host/toolchain with `rustup`, pinned Rust `1.99.1`, `wasm32-unknown-unknown`, and `trunk` (plus `wasm-bindgen`) to execute `cargo xtask wasm` and render the WASM proof.** |
| B-02 | Host toolchain drift (`rustc 1.100.1` vs pinned `1.99.1`) & architecture (`aarch64` vs target `x86_64`) | Blocked or unresolved | All executed checks ran on `aarch64` with `rustc 1.100.1` (emitting 10 new Cargo manifest warnings not present in `1.99.1`). Linux `x86_64` + pinned `1.99.1` remains the required validation environment for T02/G0 and M1–M5 gates. |
| B-03 | Upstream PR `#31874` (*Tool panels described to agents*) is open but unmerged at `860ba9eb00` | Blocked or unresolved | PR `#31874` introduces `crates/ui-egui/src/tool_form/adapter.rs`. Before starting T02, decide whether T02 builds its minimal owned-field adapter directly on `860ba9eb00` or first rebases/syncs if `#31874` lands upstream. |
| B-04 | HTTP server crate choice for `--serve` | Blocked or unresolved | `Cargo.lock` contains `http 1.5.0`, `httparse 1.10.1`, and `tokio 1.53.2`, but no HTTP server library (`crates/mcp-server/src/http.rs` is a custom `/mcp` parser). T04 must select a permissively licensed HTTP server crate (passing `cargo xtask licences --check` and `deny.toml`) rather than writing a new HTTP parser. |

---

## 3. Concrete Evidence Required for Gate G0 (Owned by T02 / #3)

Gate G0 passes **only** when [T02 / #3](https://github.com/CanLikeTo/solidcraft/issues/3) delivers and proves every item below:

| # | G0 Gate Requirement | Status | Concrete Proof Needed in T02 |
|---|---|---|---|
| G0-01 | Minimal hosted `SolveApp` / `HostedServices` seam with no window/GPU init and no unintended desktop or ambient effects | Selected for proof in T02 | Test constructs hosted controller without `eframe`/`wgpu`/display (native UI dependencies such as `solidcraft-ui-egui` may remain linked in the native server binary per `#3`/D02) and verifies no window/GPU initialization and no unintended desktop or ambient effects occur: explicit worker ownership (no implicit `"solidcraft-render"` worker spawn), no ambient disk cleanup, unsupported `Services` unset, ambient env/config cannot activate unsupported modes (`SOLIDCRAFT_FORMS_PROTOTYPE`, etc.), hosted scheduling specified explicitly, and no `rfd`/keychain/updater side effects. |
| G0-02 | Owned `ToolBody` snapshot & intent-rebinding adapter (no borrowed lifetimes across boundary) | Selected for proof in T02 | Snapshot `Kind::Primitive { cmd: "solid.box" }` fields (`length`, `width`, `height`, `pr_place`, `corner`/`center` `X`/`Y`/`Z`, `pr_op`, optional removable `position`) into owned serializable data; rebind validated intents by `(InstanceEpoch, full field ancestry)` consuming each intent once; unknown `Element`/`Accessory`/`Control` variants mark the tool explicitly unsupported rather than silently disappearing. |
| G0-03 | Shared Box completion & tick helper used by both desktop and hosted modes | Selected for proof in T02 | Extract completion/tick orchestration out of `dialogs::show` (`dialogs.rs:7733-7919`); prove desktop Box route invokes the exact same helper and passes its existing UI scenario/tests with no separate JSON-form Box implementation. |
| G0-04 | Invalid intermediate draft expressions stay editable; Apply refuses cleanly | Selected for proof in T02 | Typing an invalid expression (e.g., `"20 +"` or unknown variable) into Box `height` stays editable as draft text in the form; canonical Apply returns a refusal with zero change to `Session::doc` or `document_revision`. |
| G0-05 | Valid Box Apply, Cancel, stale-epoch rejection, and Undo preserve native analytic results | Selected for proof in T02 | Hosted round-trip creates 20 × 10 × 5 mm Box → `1,000.0 mm³`; edits height to 10 mm → `2,000.0 mm³`; Cancel restores prior committed state and rejects a late intent carrying the cancelled tool's `InstanceEpoch`; Undo restores `1,000.0 mm³`; Redo restores `2,000.0 mm³`. |
| G0-06 | Native CPU meshing produces display meshes without GPU initialization | Selected for proof in T02 | Hosted Box result meshes via `ModelBody::mesh` / `plan_mesh_at` / `warm_display_at` with zero `wgpu` adapter/device creation; triangles and bounds match the 20 × 10 × 5 mm / 20 × 10 × 10 mm box. |
| G0-07 | Thin WASM presenter renders native-generated Box form & meshes with verified dependency closure | Selected for proof in T02 | `cargo tree --target wasm32-unknown-unknown` (and `cargo xtask wasm` / `layers`) proves the WASM proof crate excludes `solidcraft-ui-egui`, `solidcraft-engine`, `solidcraft-doc`, `solidcraft-sketch`, `solidcraft-kernel`, and `solidcore` (only neutral `cad-values`/`cad-mesh`/`cad-geom` + `ui-intent`/`ui-kit`/`look`/`viewport*`). Render and inspect screenshot evidence of the WASM proof presenting the Box form and returning an intent over the test transport. |
| G0-08 | No hidden painted egui frames as production tick, and no `unsafe` thread traits | Selected for proof in T02 | Hosted controller ticks and settles completions without `egui::Context::run_ui` / scenario harness and compiles under workspace `unsafe_code = "forbid"` + `#![deny(clippy::unwrap_used, ...)]`. |
