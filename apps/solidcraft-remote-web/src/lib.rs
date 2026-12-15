//! Thin engine-free browser host for SolidCraft server mode (M0/T02 proof; extended by M1/T06+).
//!
//! Renders native-generated `solidcraft-ui-intent` tool descriptions through `solidcraft-ui-kit::present`
//! and completed native CPU display meshes (`cad_mesh::Mesh`) through `solidcraft-viewport-egui`,
//! without linking `solidcraft-ui-egui`, `solidcraft-engine`, `solidcraft-doc`, `solidcraft-sketch`,
//! `solidcraft-kernel`, or `solidcore`.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]
// Display only: camera projection and UI layout maths never touch CAD modelling state.
#![allow(clippy::disallowed_methods)]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
use std::collections::VecDeque;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use cad_values::Vec3;
use egui::{Rect, Ui, UiBuilder, pos2, vec2};
use solidcraft_remote_protocol::{IntentOutcome, ProofAction, ProofSnapshot, ScenePayload, ToolPresentation};
#[cfg(target_arch = "wasm32")]
use solidcraft_remote_protocol::{ProofIntentReply, ProofIntentRequest};
use solidcraft_theme::Tokens;
use solidcraft_ui_intent::{HostInstance, IntentQueue, Phase};
use solidcraft_ui_kit::{self as ui_kit, PresentationState};
use solidcraft_viewport::vec::Bounds;
use solidcraft_viewport::{Camera, Rgb, Scene, SceneLine, SceneMesh, StandardView};
use solidcraft_viewport_gpu::view::{Frame, GpuTarget, MAX_SECTION_PLANES, SceneSlot};

const TOP_BAR_HEIGHT: f32 = 44.0;
const PANEL_WIDTH: f32 = 340.0;

static ENGLISH: solidcraft_ui_text::Catalog =
    solidcraft_ui_text::Catalog::new("en", "English", include_str!(concat!(env!("OUT_DIR"), "/remote-web-en.json")));

/// Install SolidCraft's shared look tables (icons, glyphs, built-in themes) and English messages.
pub fn install_tables() {
    static LOCALES: [&solidcraft_ui_text::Catalog; 1] = [&ENGLISH];
    solidcraft_ui_text::install(&LOCALES);
    solidcraft_look::install_tables();
}

/// Graphics adapter metadata recorded once the viewport renderer is installed.
#[derive(Clone, Debug, Default)]
pub struct AdapterSummary {
    pub name: String,
    pub backend: String,
    pub device_type: String,
}

#[cfg(target_arch = "wasm32")]
enum TransportMessage {
    Snapshot(Result<ProofSnapshot, String>),
    Reply(Result<ProofIntentReply, String>),
}

/// Thin remote presenter and 3D viewport state.
pub struct RemoteProofApp {
    snapshot: Option<ProofSnapshot>,
    last_outcome: Option<IntentOutcome>,
    transport_error: Option<String>,
    scene_error: Option<String>,
    presentation: PresentationState,
    intent_queue: IntentQueue,
    pending_actions: VecDeque<ProofAction>,
    #[cfg(target_arch = "wasm32")]
    in_flight: bool,
    #[cfg(target_arch = "wasm32")]
    in_flight_action: Option<ProofAction>,
    #[cfg(target_arch = "wasm32")]
    initial_fetch_started: bool,
    scene_key: u64,
    scene_slot: SceneSlot,
    uploaded_scene_id: Option<u64>,
    scene_bounds: Bounds,
    cam: Camera,
    adapter: AdapterSummary,
    viewport_ready: bool,
    frame_count: u64,
    #[cfg(target_arch = "wasm32")]
    inbox: Rc<RefCell<Vec<TransportMessage>>>,
}

impl RemoteProofApp {
    /// Construct the thin browser host and install the shared viewport pipelines when a wgpu
    /// `RenderState` is available.
    pub fn new(ctx: &egui::Context, render_state: Option<&egui_wgpu::RenderState>) -> Self {
        solidcraft_look::fonts::install(ctx);
        let mut adapter = AdapterSummary::default();
        let mut viewport_ready = false;
        if let Some(rs) = render_state {
            let info = rs.adapter.get_info();
            adapter = AdapterSummary { name: info.name, backend: format!("{:?}", info.backend), device_type: format!("{:?}", info.device_type) };
            let depth = solidcraft_viewport_gpu::depth_format(&rs.device, true);
            let scene = GpuTarget { format: rs.target_format, depth: Some(depth), samples: 1, tess: false, oit: false, edges: false };
            let window = GpuTarget { format: rs.target_format, depth: None, samples: 1, tess: false, oit: false, edges: false };
            let _ = solidcraft_viewport_egui::install(rs, scene, window, false, true, |err| log::error!("remote-web GPU: {err}"));
            viewport_ready = true;
        }

        let mut app = Self {
            snapshot: None,
            last_outcome: None,
            transport_error: None,
            scene_error: None,
            presentation: PresentationState::default(),
            intent_queue: IntentQueue::default(),
            pending_actions: VecDeque::new(),
            #[cfg(target_arch = "wasm32")]
            in_flight: false,
            #[cfg(target_arch = "wasm32")]
            in_flight_action: None,
            #[cfg(target_arch = "wasm32")]
            initial_fetch_started: false,
            scene_key: 0,
            scene_slot: Arc::new(Mutex::new(None)),
            uploaded_scene_id: None,
            scene_bounds: default_bounds(),
            cam: default_iso_camera(),
            adapter,
            viewport_ready,
            frame_count: 0,
            #[cfg(target_arch = "wasm32")]
            inbox: Rc::new(RefCell::new(Vec::new())),
        };
        app.upload_scene(&ScenePayload::default());
        app
    }

    /// Install an authoritative [`ProofSnapshot`] after validating its scene buffers (C04/C05).
    pub fn install_snapshot(&mut self, snapshot: ProofSnapshot) {
        if let Err(err) = snapshot.scene.validate() {
            self.scene_error = Some(format!("rejected invalid scene payload: {err}"));
            return;
        }
        self.scene_error = None;
        if self.uploaded_scene_id != Some(snapshot.scene.scene_id) {
            self.upload_scene(&snapshot.scene);
            self.uploaded_scene_id = Some(snapshot.scene.scene_id);
        }
        self.snapshot = Some(snapshot);
    }

    /// Queue an outgoing [`ProofAction`], coalescing consecutive unsent `Phase::Live` edits to the
    /// same `(instance, node)` while never dropping `Commit`, `Cancel`, or command actions (C06).
    pub fn enqueue_action(&mut self, action: ProofAction) {
        if let ProofAction::UiIntent { intent } = &action
            && intent.phase == Phase::Live
            && let Some(ProofAction::UiIntent { intent: tail }) = self.pending_actions.back_mut()
            && tail.phase == Phase::Live
            && tail.instance == intent.instance
            && tail.node == intent.node
        {
            *tail = intent.clone();
            return;
        }
        self.pending_actions.push_back(action);
    }

    /// Pop the next queued action (used by tests and the WASM transport pump).
    pub fn take_next_action(&mut self) -> Option<ProofAction> {
        self.pending_actions.pop_front()
    }

    /// Current installed snapshot, if any.
    pub fn snapshot(&self) -> Option<&ProofSnapshot> {
        self.snapshot.as_ref()
    }

    /// Render one frame of the thin browser presenter and 3D viewport.
    pub fn show(&mut self, ui: &mut Ui) {
        solidcraft_ui_registry::clear_handles();
        self.frame_count = self.frame_count.saturating_add(1);
        #[cfg(target_arch = "wasm32")]
        self.pump_transport(ui.ctx());

        solidcraft_theme::set_dark(false);
        let t = Tokens::get();
        let whole = ui.max_rect();
        ui.painter().rect_filled(whole, 0.0, t.panel);

        let top = Rect::from_min_max(whole.min, pos2(whole.right(), whole.top() + TOP_BAR_HEIGHT));
        let panel_w = PANEL_WIDTH.min((whole.width() * 0.42).max(220.0));
        let side = Rect::from_min_max(pos2(whole.left(), top.bottom()), pos2(whole.left() + panel_w, whole.bottom()));
        let viewport = Rect::from_min_max(pos2(side.right(), top.bottom()), whole.max);

        ui.painter().rect_filled(top, 0.0, t.app_bar);
        ui.painter().hline(top.x_range(), top.bottom(), egui::Stroke::new(1.0, t.border));
        ui.scope_builder(UiBuilder::new().max_rect(top.shrink2(vec2(t.space_12, t.space_6))), |ui| self.top_bar(ui));

        ui.painter().rect_filled(side, 0.0, t.panel_header);
        ui.painter().vline(side.right(), side.y_range(), egui::Stroke::new(1.0, t.border));
        ui.scope_builder(UiBuilder::new().max_rect(side.shrink(t.space_12)), |ui| self.tool_panel(ui));

        self.viewport_view(ui, viewport);

        #[cfg(target_arch = "wasm32")]
        {
            self.pump_transport(ui.ctx());
            self.publish_browser_diagnostics(ui.ctx());
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        let t = Tokens::get();
        let snap = self.snapshot.clone();
        let applying = snap.as_ref().is_some_and(|s| s.applying);
        let tool_open = snap.as_ref().is_some_and(|s| !matches!(s.tool, ToolPresentation::None));
        let can_undo = snap.as_ref().is_some_and(|s| s.can_undo) && !tool_open && !applying;
        let can_redo = snap.as_ref().is_some_and(|s| s.can_redo) && !tool_open && !applying;
        let has_feature = snap.as_ref().is_some_and(|s| s.feature_count > 0) && !tool_open && !applying;

        ui.horizontal_centered(|ui| {
            let mark = ui.allocate_exact_size(vec2(22.0, 22.0), egui::Sense::hover()).0;
            solidcraft_look::glyphs::brand_mark(ui.painter(), mark.center());
            ui.label(egui::RichText::new("SolidCraft Remote Proof").size(t.font_heading).strong().color(t.app_bar_text));
            ui.add_space(t.space_8);

            let open_r = ui.add_enabled(!applying, |ui: &mut Ui| ui_kit::button(ui, "New Box", ui_kit::Button::Primary));
            solidcraft_ui_registry::publish_target("remote:open_box", open_r.rect);
            if open_r.clicked() {
                self.enqueue_action(ProofAction::OpenTool { command: "solid.box".into() });
            }

            let edit_r = ui.add_enabled(has_feature, |ui: &mut Ui| ui_kit::button(ui, "Edit Box", ui_kit::Button::Small));
            solidcraft_ui_registry::publish_target("remote:edit_box", edit_r.rect);
            if edit_r.clicked() {
                self.enqueue_action(ProofAction::EditFeature { feature_id: 1 });
            }

            let undo_r = ui.add_enabled(can_undo, |ui: &mut Ui| ui_kit::button(ui, "Undo", ui_kit::Button::Small));
            solidcraft_ui_registry::publish_target("remote:undo", undo_r.rect);
            if undo_r.clicked() {
                self.enqueue_action(ProofAction::Undo);
            }

            let redo_r = ui.add_enabled(can_redo, |ui: &mut Ui| ui_kit::button(ui, "Redo", ui_kit::Button::Small));
            solidcraft_ui_registry::publish_target("remote:redo", redo_r.rect);
            if redo_r.clicked() {
                self.enqueue_action(ProofAction::Redo);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let summary = match &snap {
                    Some(s) => format!(
                        "Bodies: {}  |  Volume: {:.1} mm\u{00b3}  |  Rev: {}  |  {}",
                        s.body_count,
                        s.total_volume_mm3,
                        s.document_revision,
                        if self.adapter.backend.is_empty() { "No GPU" } else { &self.adapter.backend }
                    ),
                    None => "Connecting to native hosted controller\u{2026}".into(),
                };
                ui.label(egui::RichText::new(summary).size(t.font_small).color(t.text_dim));
            });
        });
    }

    fn tool_panel(&mut self, ui: &mut Ui) {
        let t = Tokens::get();
        let inner_w = ui.available_width().max(180.0);
        egui::ScrollArea::vertical().id_salt("remote_tool_panel").max_width(inner_w).auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(inner_w);
            if let Some(err) = &self.transport_error {
                ui_kit::status_line(ui, err, ui_kit::StatusTone::Error);
                ui.add_space(t.space_6);
            }
            if let Some(err) = &self.scene_error {
                ui_kit::status_line(ui, err, ui_kit::StatusTone::Error);
                ui.add_space(t.space_6);
            }

            let tool = self.snapshot.as_ref().map(|s| s.tool.clone()).unwrap_or(ToolPresentation::None);
            match tool {
                ToolPresentation::Supported { mut described, .. } => {
                    self.overlay_pending_sets(&mut described);
                    ui_kit::present(ui, &described, &mut self.presentation, &self.intent_queue.sink(HostInstance::default()));
                    for stamped in self.intent_queue.drain() {
                        if matches!(stamped.intent.act, solidcraft_ui_intent::Act::Focus) {
                            continue;
                        }
                        if let solidcraft_ui_intent::Act::Set(ref val) = stamped.intent.act
                            && stamped.intent.phase != Phase::Cancel
                            && described.instance == stamped.intent.instance
                            && current_node_value(&described.root, &stamped.intent.node) == Some(val)
                        {
                            continue;
                        }
                        self.enqueue_action(ProofAction::UiIntent { intent: stamped.intent });
                    }
                }
                ToolPresentation::Unsupported { command, reason } => {
                    ui_kit::section_heading(ui, &format!("Unsupported tool: {command}"));
                    ui_kit::status_line(ui, &reason, ui_kit::StatusTone::Error);
                }
                ToolPresentation::None => {
                    ui_kit::section_heading(ui, "Hosted Controller");
                    ui.label(
                        egui::RichText::new("No modelling tool is open. Click New Box to load a native-generated Box description.")
                            .size(t.font_body)
                            .color(t.text_dim),
                    );
                }
            }

            if let Some(outcome) = &self.last_outcome {
                ui.add_space(t.space_12);
                let (text, tone) = match outcome {
                    IntentOutcome::Applied => ("Last outcome: Applied".to_owned(), ui_kit::StatusTone::Dim),
                    IntentOutcome::Updated => ("Last outcome: Updated".to_owned(), ui_kit::StatusTone::Dim),
                    IntentOutcome::Cancelled => ("Last outcome: Cancelled".to_owned(), ui_kit::StatusTone::Dim),
                    IntentOutcome::Pending => ("Last outcome: Pending (computing\u{2026})".to_owned(), ui_kit::StatusTone::Dim),
                    IntentOutcome::Refused { code, message } => (format!("Refused ({code:?}): {message}"), ui_kit::StatusTone::Error),
                };
                ui_kit::status_line(ui, &text, tone);
            }
        });
    }

    fn viewport_view(&mut self, ui: &mut Ui, rect: Rect) {
        solidcraft_ui_registry::publish_target("remote:viewport", rect);
        if !rect.is_positive() {
            return;
        }
        let t = Tokens::get();
        solidcraft_viewport_egui::paint_background(ui.painter(), rect, t.viewport_top, None, t.viewport_bottom);
        if !self.viewport_ready {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "3D viewport renderer unavailable",
                egui::FontId::proportional(t.font_body),
                t.text_dim,
            );
            return;
        }
        let ppp = ui.ctx().pixels_per_point();
        let width_px = (rect.width() * ppp).max(1.0);
        let height_px = (rect.height() * ppp).max(1.0);
        let aspect = f64::from(width_px / height_px);
        let mut cam = self.cam;
        let _ = cam.fit_aspect(&self.scene_bounds, aspect);
        let vp = cam.view_proj_bounds(aspect, &self.scene_bounds);
        let eye = cam.eye();
        let back = cam.back();
        let frame = Frame {
            product_lights: None,
            product: false,
            upload_error: None,
            key: self.scene_key,
            slot: Arc::clone(&self.scene_slot),
            sketch_key: 0,
            sketch_slot: Arc::new(Mutex::new(None)),
            hl_key: 0,
            hl_slot: Arc::new(Mutex::new(None)),
            hover_body: None,
            pv_key: 0,
            pv_slot: Arc::new(Mutex::new(None)),
            pv_hide: false,
            preview_bounds: None,
            view_proj: vp.to_f32(),
            turned_depth: Some(vp.turned_depth_f32()),
            back: [back.x as f32, back.y as f32, back.z as f32],
            size_px: [width_px, height_px],
            clip: [[0.0; 4]; MAX_SECTION_PLANES],
            clip_hatch: [0; MAX_SECTION_PLANES],
            selection_all: false,
            cap: [0.0; 4],
            images: Vec::new(),
            clouds: Vec::new(),
            analysis: [0.0; 8],
            analysis_colors: [0.0; 36],
            access: None,
            outline: true,
            eye: [eye.x as f32, eye.y as f32, eye.z as f32, 1.0],
            ao_radius: 0.0,
            ao_samples: 0,
            edge_px: solidcraft_viewport_gpu::view::EDGE_PX,
            occlusion: false,
            ssaa: 1.0,
            hover_tint: [0.0; 3],
            selection_tint: [0.0; 3],
            hatch: Default::default(),
            sky: [0.0, 0.0, 1.0, 1.0],
            moving: None,
            motions: Default::default(),
            ground: None,
        };
        ui.painter().add(egui_wgpu::Callback::new_paint_callback(rect, solidcraft_viewport_egui::ViewportCallback(frame)));
    }

    fn upload_scene(&mut self, payload: &ScenePayload) {
        let mut scene = Scene::default();
        for body in &payload.bodies {
            let color = Rgb(body.color[0], body.color[1], body.color[2]);
            let mesh = Arc::new(body.mesh.clone());
            let entry = if body.closed { SceneMesh::solid(mesh, color) } else { SceneMesh::sheet(mesh, color) };
            scene.meshes.push(entry);
        }
        // Lightweight reference grid on Z=0 so the viewport is visibly grounded before and after Box Apply.
        for step in -4..=4 {
            let offset = f64::from(step) * 10.0;
            let color = if step == 0 { Rgb(140, 150, 165) } else { Rgb(190, 198, 210) };
            scene.grid.push(SceneLine {
                points: vec![Vec3::new(-40.0, offset, 0.0), Vec3::new(40.0, offset, 0.0)],
                color,
                alpha: 0.65,
                width: 1.0,
                on_top: false,
                motion_slot: 0,
            });
            scene.grid.push(SceneLine {
                points: vec![Vec3::new(offset, -40.0, 0.0), Vec3::new(offset, 40.0, 0.0)],
                color,
                alpha: 0.65,
                width: 1.0,
                on_top: false,
                motion_slot: 0,
            });
        }

        self.scene_bounds = match (payload.bounds_min, payload.bounds_max) {
            (Some(min), Some(max)) => Bounds { min: Vec3::new(min[0], min[1], min[2]), max: Vec3::new(max[0], max[1], max[2]) },
            _ => default_bounds(),
        };
        self.cam = default_iso_camera();
        let gpu_scene = solidcraft_viewport_gpu::capture::scene_geometry(&scene);
        if let Ok(mut guard) = self.scene_slot.lock() {
            *guard = Some(gpu_scene);
        }
        self.scene_key = self.scene_key.saturating_add(1);
    }

    #[cfg(target_arch = "wasm32")]
    fn pump_transport(&mut self, ctx: &egui::Context) {
        let messages: Vec<TransportMessage> = self.inbox.borrow_mut().drain(..).collect();
        for msg in messages {
            self.in_flight = false;
            self.in_flight_action = None;
            match msg {
                TransportMessage::Snapshot(Ok(snap)) => {
                    self.transport_error = None;
                    self.install_snapshot(snap);
                }
                TransportMessage::Snapshot(Err(err)) => {
                    self.transport_error = Some(err);
                }
                TransportMessage::Reply(Ok(reply)) => {
                    self.transport_error = None;
                    self.last_outcome = Some(reply.outcome);
                    self.install_snapshot(reply.snapshot);
                }
                TransportMessage::Reply(Err(err)) => {
                    self.transport_error = Some(err);
                }
            }
        }

        if !self.initial_fetch_started {
            self.initial_fetch_started = true;
            self.in_flight = true;
            let inbox = Rc::clone(&self.inbox);
            let ctx = ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let res = fetch_snapshot().await;
                inbox.borrow_mut().push(TransportMessage::Snapshot(res));
                ctx.request_repaint();
            });
            return;
        }

        if !self.in_flight {
            if let Some(action) = self.pending_actions.pop_front() {
                self.in_flight = true;
                self.in_flight_action = Some(action.clone());
                let request = ProofIntentRequest { snapshot_id: self.snapshot.as_ref().map(|s| s.snapshot_id), action };
                let inbox = Rc::clone(&self.inbox);
                let ctx = ctx.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let res = post_intent(&request).await;
                    inbox.borrow_mut().push(TransportMessage::Reply(res));
                    ctx.request_repaint();
                });
            } else if self.snapshot.as_ref().is_some_and(|s| s.applying) {
                self.in_flight = true;
                let request = ProofIntentRequest { snapshot_id: self.snapshot.as_ref().map(|s| s.snapshot_id), action: ProofAction::Tick };
                let inbox = Rc::clone(&self.inbox);
                let ctx = ctx.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let res = post_intent(&request).await;
                    inbox.borrow_mut().push(TransportMessage::Reply(res));
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                });
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn publish_browser_diagnostics(&self, ctx: &egui::Context) {
        let Some(window) = web_sys::window() else { return };
        let mut targets = serde_json::Map::new();
        for prefix in ["intent:", "remote:"] {
            for (name, rect) in solidcraft_ui_registry::rects(prefix) {
                targets.insert(
                    name,
                    serde_json::json!({
                        "x": rect.min.x,
                        "y": rect.min.y,
                        "w": rect.width(),
                        "h": rect.height(),
                        "cx": rect.center().x,
                        "cy": rect.center().y,
                    }),
                );
            }
        }
        let (tool_kind, tool_command, tool_epoch, field_values) = match self.snapshot.as_ref().map(|s| &s.tool) {
            Some(ToolPresentation::Supported { command, described }) => {
                let mut values = serde_json::Map::new();
                collect_field_values(&described.root, &mut values);
                ("supported", Some(command.as_str()), Some(described.instance.instance), values)
            }
            Some(ToolPresentation::Unsupported { command, .. }) => ("unsupported", Some(command.as_str()), None, serde_json::Map::new()),
            _ => ("none", None, None, serde_json::Map::new()),
        };
        let payload = serde_json::json!({
            "ready": self.snapshot.is_some() && self.frame_count >= 2,
            "frame_count": self.frame_count,
            "in_flight": self.in_flight,
            "pending_count": self.pending_actions.len(),
            "pixels_per_point": ctx.pixels_per_point(),
            "snapshot_id": self.snapshot.as_ref().map(|s| s.snapshot_id),
            "document_revision": self.snapshot.as_ref().map(|s| s.document_revision),
            "scene_id": self.snapshot.as_ref().map(|s| s.scene.scene_id),
            "body_count": self.snapshot.as_ref().map(|s| s.body_count),
            "total_volume_mm3": self.snapshot.as_ref().map(|s| s.total_volume_mm3),
            "applying": self.snapshot.as_ref().map(|s| s.applying),
            "tool_kind": tool_kind,
            "tool_command": tool_command,
            "tool_epoch": tool_epoch,
            "field_values": field_values,
            "last_outcome": self.last_outcome,
            "error": self.snapshot.as_ref().and_then(|s| s.error.as_deref()).or(self.transport_error.as_deref()).or(self.scene_error.as_deref()),
            "gpu_adapter": self.adapter.name,
            "gpu_backend": self.adapter.backend,
            "gpu_device_type": self.adapter.device_type,
            "viewport_ready": self.viewport_ready,
            "targets": targets,
        });
        if let Ok(json_text) = serde_json::to_string(&payload)
            && let Ok(js_val) = js_sys::JSON::parse(&json_text)
        {
            let _ = js_sys::Reflect::set(&window, &wasm_bindgen::JsValue::from_str("__solidcraft_remote_proof"), &js_val);
        }
    }
    fn overlay_pending_sets(&self, described: &mut solidcraft_ui_intent::Described) {
        #[cfg(target_arch = "wasm32")]
        let in_flight = self.in_flight_action.iter();
        #[cfg(not(target_arch = "wasm32"))]
        let in_flight = std::iter::empty::<&ProofAction>();
        for action in in_flight.chain(self.pending_actions.iter()) {
            if let ProofAction::UiIntent { intent } = action
                && intent.instance == described.instance
                && intent.phase != Phase::Cancel
                && let solidcraft_ui_intent::Act::Set(val) = &intent.act
            {
                apply_node_value(&mut described.root, &intent.node, val);
            }
        }
    }
}

fn current_node_value<'a>(
    node: &'a solidcraft_ui_intent::Node,
    target: &solidcraft_ui_intent::NodeId,
) -> Option<&'a solidcraft_ui_intent::ValueData> {
    use solidcraft_ui_intent::NodeKind;
    if &node.id == target {
        if let NodeKind::Value(v) = &node.kind {
            return Some(&v.value);
        }
        return None;
    }
    let children: &[solidcraft_ui_intent::Node] = match &node.kind {
        NodeKind::Group { children, .. }
        | NodeKind::FocusScope { children }
        | NodeKind::Modal { children, .. }
        | NodeKind::ActionSet { children, .. }
        | NodeKind::Menu { children, .. } => children,
        _ => &[],
    };
    for child in children {
        if let Some(found) = current_node_value(child, target) {
            return Some(found);
        }
    }
    None
}

fn apply_node_value(node: &mut solidcraft_ui_intent::Node, target: &solidcraft_ui_intent::NodeId, value: &solidcraft_ui_intent::ValueData) -> bool {
    use solidcraft_ui_intent::NodeKind;
    if &node.id == target {
        if let NodeKind::Value(v) = &mut node.kind {
            v.value = value.clone();
            return true;
        }
        return false;
    }
    let children: &mut [solidcraft_ui_intent::Node] = match &mut node.kind {
        NodeKind::Group { children, .. }
        | NodeKind::FocusScope { children }
        | NodeKind::Modal { children, .. }
        | NodeKind::ActionSet { children, .. }
        | NodeKind::Menu { children, .. } => children,
        _ => &mut [],
    };
    for child in children {
        if apply_node_value(child, target, value) {
            return true;
        }
    }
    false
}

#[cfg(target_arch = "wasm32")]
fn collect_field_values(node: &solidcraft_ui_intent::Node, out: &mut serde_json::Map<String, serde_json::Value>) {
    use solidcraft_ui_intent::{NodeKind, ValueData};
    match &node.kind {
        NodeKind::Value(v) => {
            let text = match &v.value {
                ValueData::Expression(s) | ValueData::Text(s) | ValueData::Search(s) => s.clone(),
                ValueData::Choice(picks) => picks.join(","),
                ValueData::Bool(b) => b.to_string(),
                _ => return,
            };
            out.insert(node.id.as_str().to_owned(), serde_json::Value::String(text));
        }
        NodeKind::Group { children, .. }
        | NodeKind::FocusScope { children }
        | NodeKind::Modal { children, .. }
        | NodeKind::ActionSet { children, .. }
        | NodeKind::Menu { children, .. } => {
            for child in children {
                collect_field_values(child, out);
            }
        }
        _ => {}
    }
}

fn default_bounds() -> Bounds {
    Bounds { min: Vec3::new(-15.0, -15.0, -2.0), max: Vec3::new(25.0, 20.0, 15.0) }
}

fn default_iso_camera() -> Camera {
    let mut cam = Camera::default();
    cam.set_view(StandardView::Iso);
    cam
}

#[cfg(target_arch = "wasm32")]
async fn fetch_snapshot() -> Result<ProofSnapshot, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window().ok_or_else(|| "missing browser window".to_owned())?;
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_mode(web_sys::RequestMode::SameOrigin);
    let request = web_sys::Request::new_with_str_and_init("./api/snapshot", &init).map_err(|e| format!("request init failed: {e:?}"))?;
    let resp_val = JsFuture::from(window.fetch_with_request(&request)).await.map_err(|e| format!("snapshot fetch failed: {e:?}"))?;
    let resp: web_sys::Response = resp_val.dyn_into().map_err(|_| "unexpected fetch response type".to_owned())?;
    if !resp.ok() {
        return Err(format!("GET ./api/snapshot failed with HTTP {}", resp.status()));
    }
    let text_promise = resp.text().map_err(|e| format!("response text failed: {e:?}"))?;
    let text_val = JsFuture::from(text_promise).await.map_err(|e| format!("await response text failed: {e:?}"))?;
    let text = text_val.as_string().ok_or_else(|| "snapshot response was not text".to_owned())?;
    serde_json::from_str(&text).map_err(|e| format!("invalid snapshot JSON: {e}"))
}

#[cfg(target_arch = "wasm32")]
async fn post_intent(req: &ProofIntentRequest) -> Result<ProofIntentReply, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window().ok_or_else(|| "missing browser window".to_owned())?;
    let body = serde_json::to_string(req).map_err(|e| format!("serialize intent failed: {e}"))?;
    let headers = web_sys::Headers::new().map_err(|e| format!("headers init failed: {e:?}"))?;
    headers.set("Content-Type", "application/json").map_err(|e| format!("set Content-Type failed: {e:?}"))?;
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_mode(web_sys::RequestMode::SameOrigin);
    init.set_headers(&headers);
    init.set_body(&wasm_bindgen::JsValue::from_str(&body));
    let request = web_sys::Request::new_with_str_and_init("./api/intent", &init).map_err(|e| format!("intent request init failed: {e:?}"))?;
    let resp_val = JsFuture::from(window.fetch_with_request(&request)).await.map_err(|e| format!("intent fetch failed: {e:?}"))?;
    let resp: web_sys::Response = resp_val.dyn_into().map_err(|_| "unexpected intent response type".to_owned())?;
    if !resp.ok() {
        return Err(format!("POST ./api/intent failed with HTTP {}", resp.status()));
    }
    let text_promise = resp.text().map_err(|e| format!("intent response text failed: {e:?}"))?;
    let text_val = JsFuture::from(text_promise).await.map_err(|e| format!("await intent text failed: {e:?}"))?;
    let text = text_val.as_string().ok_or_else(|| "intent response was not text".to_owned())?;
    serde_json::from_str(&text).map_err(|e| format!("invalid intent reply JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use solidcraft_ui_intent::{Act, InstanceEpoch, Intent, NodeId, ValueData};

    #[test]
    fn live_intents_coalesce_without_dropping_commit() {
        install_tables();
        let ctx = egui::Context::default();
        let mut app = RemoteProofApp::new(&ctx, None);
        let epoch = InstanceEpoch { module: "tool_panel".into(), instance: 1 };
        let node = NodeId::new("tool_panel/fields/height").unwrap();
        app.enqueue_action(ProofAction::UiIntent {
            intent: Intent { node: node.clone(), instance: epoch.clone(), act: Act::Set(ValueData::Expression("1".into())), phase: Phase::Live },
        });
        app.enqueue_action(ProofAction::UiIntent {
            intent: Intent { node: node.clone(), instance: epoch.clone(), act: Act::Set(ValueData::Expression("10".into())), phase: Phase::Live },
        });
        app.enqueue_action(ProofAction::UiIntent {
            intent: Intent { node: node.clone(), instance: epoch, act: Act::Set(ValueData::Expression("10".into())), phase: Phase::Commit },
        });
        let first = app.take_next_action().unwrap();
        let second = app.take_next_action().unwrap();
        assert!(app.take_next_action().is_none());
        assert!(
            matches!(first, ProofAction::UiIntent { intent } if intent.phase == Phase::Live && intent.act == Act::Set(ValueData::Expression("10".into())))
        );
        assert!(matches!(second, ProofAction::UiIntent { intent } if intent.phase == Phase::Commit));
    }
}
