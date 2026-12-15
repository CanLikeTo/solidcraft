# `solidcraft-remote-protocol`

Toolkit-free, owned message envelopes shared by SolidCraft's hosted native
controller and the thin browser host (`apps/solidcraft-remote-web`).

This crate carries no UI toolkit, engine, document, sketch solver, or kernel
dependencies. It reuses `solidcraft-ui-intent` for semantic UI descriptions and
intents and `cad-mesh` / `cad-values` for neutral display geometry.

Introduced in M0/T02 (`CanLikeTo/solidcraft#3`) with the minimal envelopes
needed to prove the existing Box tool across an owned-data boundary, and
designed to be extended in M1/T04 (`#5`) and M2/T07 (`#8`).
