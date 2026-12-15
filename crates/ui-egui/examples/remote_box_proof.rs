//! M0/T02 live loopback HTTP + headless Chromium CDP proof runner (`CanLikeTo/solidcraft#3`).
//!
//! Starts one native hosted controller owner thread (`HostedController`), serves the compiled
//! thin `apps/solidcraft-remote-web` WASM bundle plus `/api/snapshot` and `/api/intent` over
//! loopback (`tiny_http` on `127.0.0.1:0`), drives Chromium via CDP against the real rendered
//! `ui-kit::present` Box form controls, asserts native analytic geometry & lifecycle outcomes,
//! verifies stale cancelled-epoch rejection, and captures screenshots + a structured trace.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]
#![allow(clippy::print_stderr)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use solidcraft_engine::Session;
use solidcraft_remote_protocol::{IntentOutcome, ProofAction, ProofIntentReply, ProofIntentRequest, ProofSnapshot};
use solidcraft_ui_egui::HostedConfig;
use solidcraft_ui_egui::hosted::HostedController;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const MAX_INTENT_BODY_BYTES: usize = 1024 * 1024;
const STEP_TIMEOUT: Duration = Duration::from_secs(45);

enum OwnerMsg {
    Snapshot(mpsc::Sender<ProofSnapshot>),
    Intent(ProofIntentRequest, mpsc::Sender<ProofIntentReply>),
    Shutdown,
}

#[derive(Clone, Debug, Serialize)]
struct TraceEvent {
    seq: u64,
    endpoint: String,
    action: Option<ProofAction>,
    outcome: Option<IntentOutcome>,
    snapshot_id: u64,
    document_revision: u64,
    scene_id: u64,
    body_count: usize,
    total_volume_mm3: f64,
    applying: bool,
    tool_kind: String,
    error: Option<String>,
}

#[derive(Serialize)]
struct ProofReport {
    arch: String,
    site_dir: String,
    bundle_files: BTreeMap<String, String>,
    chromium_version: String,
    url: String,
    gpu_adapter: String,
    gpu_backend: String,
    gpu_device_type: String,
    viewport_pixel_diffs: BTreeMap<String, usize>,
    screenshots: Vec<String>,
    trace: Vec<TraceEvent>,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("remote_box_proof FAILED: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    solidcraft_engine_app::install();
    let mut site_dir = PathBuf::from("dist/remote-web");
    let mut out_dir = PathBuf::from("docs/remote-server/evidence/t02");
    let mut query = String::from("?webgl");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--site" => site_dir = PathBuf::from(args.next().ok_or("--site requires a path")?),
            "--out-dir" => out_dir = PathBuf::from(args.next().ok_or("--out-dir requires a path")?),
            "--webgpu" => query.clear(),
            "--webgl" => query = "?webgl".into(),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let site_dir = site_dir.canonicalize().map_err(|e| format!("site dir {}: {e}", site_dir.display()))?;
    if !site_dir.join("index.html").is_file() {
        return Err(format!("missing {}/index.html (build apps/solidcraft-remote-web with trunk first)", site_dir.display()));
    }
    fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    let bundle_files = hash_bundle_dir(&site_dir)?;

    // 1. Start the single native controller owner thread (non-Send SolveApp lives exclusively here).
    let (owner_tx, owner_rx) = mpsc::sync_channel::<OwnerMsg>(16);
    let trace: Arc<Mutex<Vec<TraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let trace_owner = Arc::clone(&trace);
    let owner_handle = std::thread::Builder::new()
        .name("hosted-controller-owner".into())
        .spawn(move || {
            let mut controller = HostedController::new(
                Session::default(),
                HostedConfig { apply_off_thread: Some(Duration::ZERO), import_cache_dir: None, wake: None },
            );
            let mut seq: u64 = 0;
            while let Ok(msg) = owner_rx.recv() {
                match msg {
                    OwnerMsg::Snapshot(reply) => {
                        let snap = controller.snapshot();
                        seq = seq.saturating_add(1);
                        record_trace(&trace_owner, seq, "GET /api/snapshot", None, None, &snap);
                        let _ = reply.send(snap);
                    }
                    OwnerMsg::Intent(req, reply) => {
                        let action = req.action.clone();
                        let res = controller.handle_request(req);
                        seq = seq.saturating_add(1);
                        record_trace(&trace_owner, seq, "POST /api/intent", Some(action), Some(res.outcome.clone()), &res.snapshot);
                        let _ = reply.send(res);
                    }
                    OwnerMsg::Shutdown => break,
                }
            }
        })
        .map_err(|e| format!("spawn controller owner thread: {e}"))?;

    // 2. Start the test-only loopback HTTP server using tiny_http on an ephemeral port.
    let server = Arc::new(Server::http("127.0.0.1:0").map_err(|e| format!("bind loopback HTTP server: {e}"))?);
    let port = server.server_addr().to_ip().map(|addr| addr.port()).ok_or_else(|| "server did not bind to an IP address".to_owned())?;
    let server_worker = Arc::clone(&server);
    let site_for_server = site_dir.clone();
    let owner_for_server = owner_tx.clone();
    let http_handle = std::thread::Builder::new()
        .name("proof-http-bridge".into())
        .spawn(move || {
            for request in server_worker.incoming_requests() {
                handle_http_request(request, &site_for_server, &owner_for_server);
            }
        })
        .map_err(|e| format!("spawn HTTP server thread: {e}"))?;

    // 3. Discover and launch headless Chromium with CDP.
    let chrome_exe = find_chrome().ok_or_else(|| "Chromium/Chrome executable not found (set CHROME)".to_owned())?;
    let chromium_version = read_chrome_version(&chrome_exe)?;
    let profile_dir = std::env::temp_dir().join(format!("solidcraft-t02-cdp-{}", std::process::id()));
    let _ = fs::remove_dir_all(&profile_dir);
    fs::create_dir_all(&profile_dir).map_err(|e| format!("create profile dir: {e}"))?;

    let url = format!("http://127.0.0.1:{port}/{query}");
    let proof_result = (|| -> Result<ProofReport, String> {
        let chrome = Chrome::launch(&chrome_exe, &profile_dir)?;
        let mut cdp = chrome.connect()?;
        let _ = cdp.call("Page.enable", json!({}))?;
        let _ = cdp.call("Runtime.enable", json!({}))?;
        let _ = cdp.call("Emulation.setDeviceMetricsOverride", json!({ "width": 1280, "height": 800, "deviceScaleFactor": 1, "mobile": false }))?;
        let _ = cdp.call("Page.navigate", json!({ "url": url }))?;
        let _ = cdp.call("Page.bringToFront", json!({}))?;

        // Wait for WASM proof to load initial native snapshot and paint frames.
        let initial = wait_until(&mut cdp, "initial snapshot ready", |state| {
            state["ready"].as_bool() == Some(true)
                && state["viewport_ready"].as_bool() == Some(true)
                && state["targets"]["remote:open_box"].is_object()
        })?;
        let gpu_adapter = initial["gpu_adapter"].as_str().unwrap_or("unknown").to_owned();
        let gpu_backend = initial["gpu_backend"].as_str().unwrap_or("unknown").to_owned();
        let gpu_device_type = initial["gpu_device_type"].as_str().unwrap_or("unknown").to_owned();

        let mut screenshots = Vec::new();
        let mut captured_pngs: BTreeMap<String, Vec<u8>> = BTreeMap::new();

        // Step A: Click "New Box" -> native Box description presented through ui_kit::present.
        click_target(&mut cdp, "remote:open_box")?;
        let box_open = wait_until(&mut cdp, "Box form open", |state| {
            state["tool_kind"].as_str() == Some("supported")
                && state["tool_command"].as_str() == Some("solid.box")
                && state["in_flight"].as_bool() == Some(false)
                && state["targets"]["intent:tool_panel/fields/length"].is_object()
                && state["targets"]["intent:tool_panel/fields/width"].is_object()
                && state["targets"]["intent:tool_panel/fields/height"].is_object()
                && state["targets"]["intent:tool_panel/actions/ok"].is_object()
                && state["targets"]["intent:tool_panel/actions/cancel"].is_object()
        })?;
        let shot1 = capture_screenshot(&mut cdp, &out_dir, "01-box-open.png")?;
        screenshots.push("01-box-open.png".into());
        captured_pngs.insert("01-box-open.png".into(), shot1);
        let rev_before_refusal = box_open["document_revision"].as_u64().ok_or("missing document_revision")?;

        // Step B: Enter length=20, width=10, invalid intermediate height="20 +", click OK -> native refusal, draft stays editable.
        replace_field_text(&mut cdp, "tool_panel/fields/length", "20")?;
        replace_field_text(&mut cdp, "tool_panel/fields/width", "10")?;
        replace_field_text(&mut cdp, "tool_panel/fields/height", "20 +")?;
        click_target(&mut cdp, "intent:tool_panel/actions/ok")?;
        let refused_state = wait_until(&mut cdp, "invalid expression refusal", |state| {
            state["in_flight"].as_bool() == Some(false)
                && state["pending_count"].as_u64() == Some(0)
                && state["last_outcome"]["status"].as_str() == Some("refused")
                && state["last_outcome"]["code"].as_str() == Some("apply_refused")
        })?;
        if refused_state["document_revision"].as_u64() != Some(rev_before_refusal) {
            return Err(format!("invalid Apply changed document_revision: {refused_state}"));
        }
        if refused_state["body_count"].as_u64() != Some(0) {
            return Err(format!("invalid Apply created bodies: {refused_state}"));
        }
        if refused_state["tool_kind"].as_str() != Some("supported") {
            return Err(format!("invalid Apply closed Box dialog instead of keeping draft editable: {refused_state}"));
        }
        let shot2 = capture_screenshot(&mut cdp, &out_dir, "02-invalid-draft-refused.png")?;
        screenshots.push("02-invalid-draft-refused.png".into());
        captured_pngs.insert("02-invalid-draft-refused.png".into(), shot2);

        // Step C: Fix height to "5" and click OK -> off-thread Box Apply + tick -> 1,000.0 mm^3 + 3D mesh rendered!
        replace_field_text(&mut cdp, "tool_panel/fields/height", "5")?;
        click_target(&mut cdp, "intent:tool_panel/actions/ok")?;
        let applied_state = wait_until(&mut cdp, "20x10x5 Box applied", |state| {
            state["in_flight"].as_bool() == Some(false)
                && state["applying"].as_bool() == Some(false)
                && state["tool_kind"].as_str() == Some("none")
                && state["body_count"].as_u64() == Some(1)
        })?;
        assert_volume(&applied_state, 1000.0, "20x10x5 Box apply")?;
        wait_frames(&mut cdp, 3)?;
        let shot3 = capture_screenshot(&mut cdp, &out_dir, "03-box-applied-20x10x5.png")?;
        screenshots.push("03-box-applied-20x10x5.png".into());
        captured_pngs.insert("03-box-applied-20x10x5.png".into(), shot3);

        // Step D: Click "Edit Box", change height to "10", click OK -> 2,000.0 mm^3 + updated 3D mesh!
        click_target(&mut cdp, "remote:edit_box")?;
        let _ = wait_until(&mut cdp, "Edit Box open", |state| {
            state["tool_kind"].as_str() == Some("supported")
                && state["in_flight"].as_bool() == Some(false)
                && state["targets"]["intent:tool_panel/fields/height"].is_object()
        })?;
        replace_field_text(&mut cdp, "tool_panel/fields/height", "10")?;
        click_target(&mut cdp, "intent:tool_panel/actions/ok")?;
        let edited_state = wait_until(&mut cdp, "20x10x10 Box edited", |state| {
            state["in_flight"].as_bool() == Some(false)
                && state["applying"].as_bool() == Some(false)
                && state["tool_kind"].as_str() == Some("none")
                && state["total_volume_mm3"].as_f64().is_some_and(|v| (v - 2000.0).abs() < 1e-2)
        })?;
        assert_volume(&edited_state, 2000.0, "20x10x10 Box edit")?;
        wait_frames(&mut cdp, 3)?;
        let shot4 = capture_screenshot(&mut cdp, &out_dir, "04-box-edited-20x10x10.png")?;
        screenshots.push("04-box-edited-20x10x10.png".into());
        captured_pngs.insert("04-box-edited-20x10x10.png".into(), shot4);

        // Step E: Reopen Edit Box, modify height to 50, click Cancel -> volume remains 2,000.0 mm^3, and stale cancelled epoch is refused!
        click_target(&mut cdp, "remote:edit_box")?;
        let cancel_open = wait_until(&mut cdp, "Edit Box open for cancel", |state| {
            state["tool_kind"].as_str() == Some("supported")
                && state["in_flight"].as_bool() == Some(false)
                && state["targets"]["intent:tool_panel/actions/cancel"].is_object()
        })?;
        let cancelled_epoch = cancel_open["tool_epoch"].as_u64().ok_or("missing tool_epoch before cancel")?;
        replace_field_text(&mut cdp, "tool_panel/fields/height", "50")?;
        click_target(&mut cdp, "intent:tool_panel/actions/cancel")?;
        let cancelled_state = wait_until(&mut cdp, "Box edit cancelled", |state| {
            state["in_flight"].as_bool() == Some(false) && state["tool_kind"].as_str() == Some("none")
        })?;
        assert_volume(&cancelled_state, 2000.0, "after Cancel")?;

        // Probe stale-epoch rejection directly from the browser over the live HTTP transport.
        let stale_js = format!(
            "(async () => {{ \
                const resp = await fetch('./api/intent', {{ \
                    method: 'POST', \
                    headers: {{ 'Content-Type': 'application/json' }}, \
                    body: JSON.stringify({{ \
                        snapshot_id: null, \
                        action: {{ \
                            kind: 'ui_intent', \
                            intent: {{ \
                                node: 'tool_panel/actions/ok', \
                                instance: {{ module: 'tool_panel', instance: {cancelled_epoch} }}, \
                                act: 'activate', \
                                phase: 'commit' \
                            }} \
                        }} \
                    }}) \
                }}); \
                return await resp.json(); \
            }})()"
        );
        let stale_reply = cdp.eval(&stale_js)?;
        if stale_reply["outcome"]["status"].as_str() != Some("refused") || stale_reply["outcome"]["code"].as_str() != Some("stale_tool_epoch") {
            return Err(format!("expected stale_tool_epoch refusal for cancelled epoch {cancelled_epoch}, got {stale_reply}"));
        }

        // Step F: Click Undo -> 1,000.0 mm^3, capture screenshot; click Redo -> 2,000.0 mm^3.
        click_target(&mut cdp, "remote:undo")?;
        let undone_state = wait_until(&mut cdp, "Undo restores 1000 mm3", |state| {
            state["in_flight"].as_bool() == Some(false) && state["total_volume_mm3"].as_f64().is_some_and(|v| (v - 1000.0).abs() < 1e-2)
        })?;
        assert_volume(&undone_state, 1000.0, "after Undo")?;
        wait_frames(&mut cdp, 3)?;
        let shot5 = capture_screenshot(&mut cdp, &out_dir, "05-after-undo-1000mm3.png")?;
        screenshots.push("05-after-undo-1000mm3.png".into());
        captured_pngs.insert("05-after-undo-1000mm3.png".into(), shot5);

        click_target(&mut cdp, "remote:redo")?;
        let redone_state = wait_until(&mut cdp, "Redo restores 2000 mm3", |state| {
            state["in_flight"].as_bool() == Some(false) && state["total_volume_mm3"].as_f64().is_some_and(|v| (v - 2000.0).abs() < 1e-2)
        })?;
        assert_volume(&redone_state, 2000.0, "after Redo")?;

        // Quantitative check that the 3D viewport pixels actually changed when the Box rendered and grew.
        let vp_rect = extract_rect(&applied_state["targets"]["remote:viewport"])?;
        let mut diffs = BTreeMap::new();
        let d_open_to_box = diff_viewport_png(
            captured_pngs.get("01-box-open.png").ok_or("missing shot1")?,
            captured_pngs.get("03-box-applied-20x10x5.png").ok_or("missing shot3")?,
            vp_rect,
        )?;
        let d_box_to_edit = diff_viewport_png(
            captured_pngs.get("03-box-applied-20x10x5.png").ok_or("missing shot3")?,
            captured_pngs.get("04-box-edited-20x10x10.png").ok_or("missing shot4")?,
            vp_rect,
        )?;
        let d_edit_to_undo = diff_viewport_png(
            captured_pngs.get("04-box-edited-20x10x10.png").ok_or("missing shot4")?,
            captured_pngs.get("05-after-undo-1000mm3.png").ok_or("missing shot5")?,
            vp_rect,
        )?;
        diffs.insert("01_empty_vs_03_20x10x5".into(), d_open_to_box);
        diffs.insert("03_20x10x5_vs_04_20x10x10".into(), d_box_to_edit);
        diffs.insert("04_20x10x10_vs_05_undo".into(), d_edit_to_undo);
        if d_open_to_box < 500 || d_box_to_edit < 100 || d_edit_to_undo < 100 {
            return Err(format!("3D viewport did not visually update across Box apply/edit/undo: {diffs:?}"));
        }

        let recorded_trace = trace.lock().map_err(|_| "trace mutex poisoned".to_owned())?.clone();
        Ok(ProofReport {
            arch: std::env::consts::ARCH.into(),
            site_dir: site_dir.display().to_string(),
            bundle_files,
            chromium_version,
            url: url.clone(),
            gpu_adapter,
            gpu_backend,
            gpu_device_type,
            viewport_pixel_diffs: diffs,
            screenshots,
            trace: recorded_trace,
        })
    })();

    // Clean shutdown.
    server.unblock();
    let _ = owner_tx.send(OwnerMsg::Shutdown);
    let _ = http_handle.join();
    let _ = owner_handle.join();
    let _ = fs::remove_dir_all(&profile_dir);
    if let Err(err) = &proof_result
        && let Ok(events) = trace.lock()
    {
        eprintln!("Recorded server trace ({} events) before failure ({err}):", events.len());
        for ev in events.iter() {
            eprintln!(
                "  #{}: {} action={:?} outcome={:?} snap={} rev={} bodies={} vol={:.1} tool={}",
                ev.seq, ev.endpoint, ev.action, ev.outcome, ev.snapshot_id, ev.document_revision, ev.body_count, ev.total_volume_mm3, ev.tool_kind
            );
        }
    }

    let report = proof_result?;
    let report_path = out_dir.join("roundtrip-trace.json");
    let pretty = serde_json::to_string_pretty(&report).map_err(|e| format!("serialize report: {e}"))?;
    fs::write(&report_path, pretty).map_err(|e| format!("write {}: {e}", report_path.display()))?;
    eprintln!(
        "remote_box_proof PASSED (arch={}, backend={} / {}, trace_events={}, viewport_diffs={:?}, report={})",
        report.arch,
        report.gpu_backend,
        report.gpu_adapter,
        report.trace.len(),
        report.viewport_pixel_diffs,
        report_path.display()
    );
    Ok(())
}

fn record_trace(
    trace: &Arc<Mutex<Vec<TraceEvent>>>,
    seq: u64,
    endpoint: &str,
    action: Option<ProofAction>,
    outcome: Option<IntentOutcome>,
    snap: &ProofSnapshot,
) {
    let tool_kind = match &snap.tool {
        solidcraft_remote_protocol::ToolPresentation::None => "none",
        solidcraft_remote_protocol::ToolPresentation::Supported { .. } => "supported",
        solidcraft_remote_protocol::ToolPresentation::Unsupported { .. } => "unsupported",
    };
    if let Ok(mut guard) = trace.lock() {
        guard.push(TraceEvent {
            seq,
            endpoint: endpoint.into(),
            action,
            outcome,
            snapshot_id: snap.snapshot_id,
            document_revision: snap.document_revision,
            scene_id: snap.scene.scene_id,
            body_count: snap.body_count,
            total_volume_mm3: snap.total_volume_mm3,
            applying: snap.applying,
            tool_kind: tool_kind.into(),
            error: snap.error.clone(),
        });
    }
}

fn handle_http_request(mut request: Request, site_dir: &Path, owner_tx: &mpsc::SyncSender<OwnerMsg>) {
    let raw_url = request.url().to_owned();
    let path = raw_url.split('?').next().unwrap_or("/");
    match (request.method(), path) {
        (&Method::Get, "/api/snapshot") => {
            let (tx, rx) = mpsc::channel();
            if owner_tx.send(OwnerMsg::Snapshot(tx)).is_err() {
                let _ = request.respond(json_response(503, r#"{"error":"controller owner stopped"}"#));
                return;
            }
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(snap) => match serde_json::to_string(&snap) {
                    Ok(body) => {
                        let _ = request.respond(json_response(200, &body));
                    }
                    Err(err) => {
                        let _ = request.respond(json_response(500, &json!({"error": err.to_string()}).to_string()));
                    }
                },
                Err(_) => {
                    let _ = request.respond(json_response(504, r#"{"error":"controller owner timed out"}"#));
                }
            }
        }
        (&Method::Post, "/api/intent") => {
            let mut buf = Vec::new();
            let read_res = request.as_reader().take((MAX_INTENT_BODY_BYTES + 1) as u64).read_to_end(&mut buf);
            if read_res.is_err() || buf.len() > MAX_INTENT_BODY_BYTES {
                let _ = request.respond(json_response(413, r#"{"error":"request body too large or unreadable"}"#));
                return;
            }
            let parsed: Result<ProofIntentRequest, _> = serde_json::from_slice(&buf);
            let req = match parsed {
                Ok(r) => r,
                Err(err) => {
                    let _ = request.respond(json_response(400, &json!({"error": format!("invalid JSON: {err}")}).to_string()));
                    return;
                }
            };
            let (tx, rx) = mpsc::channel();
            if owner_tx.send(OwnerMsg::Intent(req, tx)).is_err() {
                let _ = request.respond(json_response(503, r#"{"error":"controller owner stopped"}"#));
                return;
            }
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(reply) => match serde_json::to_string(&reply) {
                    Ok(body) => {
                        let _ = request.respond(json_response(200, &body));
                    }
                    Err(err) => {
                        let _ = request.respond(json_response(500, &json!({"error": err.to_string()}).to_string()));
                    }
                },
                Err(_) => {
                    let _ = request.respond(json_response(504, r#"{"error":"controller owner timed out"}"#));
                }
            }
        }
        (&Method::Get, _) => serve_static(request, site_dir, path),
        _ => {
            let _ = request.respond(Response::from_string("Method Not Allowed").with_status_code(StatusCode(405)));
        }
    }
}

fn serve_static(request: Request, site_dir: &Path, path: &str) {
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.contains("..") || rel.contains('\\') || rel.contains('\0') {
        let _ = request.respond(Response::from_string("Forbidden").with_status_code(StatusCode(403)));
        return;
    }
    let candidate = site_dir.join(rel);
    let Ok(canonical) = candidate.canonicalize() else {
        let _ = request.respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
        return;
    };
    if !canonical.starts_with(site_dir) || !canonical.is_file() {
        let _ = request.respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
        return;
    }
    let Ok(bytes) = fs::read(&canonical) else {
        let _ = request.respond(Response::from_string("Read Error").with_status_code(StatusCode(500)));
        return;
    };
    let mime = match canonical.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    };
    let mut resp = Response::from_data(bytes).with_status_code(StatusCode(200));
    if let Ok(ct) = Header::from_bytes("Content-Type", mime) {
        resp = resp.with_header(ct);
    }
    if let Ok(cc) = Header::from_bytes("Cache-Control", "no-store") {
        resp = resp.with_header(cc);
    }
    let _ = request.respond(resp);
}

fn json_response(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut resp = Response::from_string(body).with_status_code(StatusCode(status));
    if let Ok(ct) = Header::from_bytes("Content-Type", "application/json") {
        resp = resp.with_header(ct);
    }
    if let Ok(cc) = Header::from_bytes("Cache-Control", "no-store") {
        resp = resp.with_header(cc);
    }
    resp
}

fn hash_bundle_dir(site_dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let entries = fs::read_dir(site_dir).map_err(|e| format!("read {}: {e}", site_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let path = entry.path();
        if path.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            let digest = format!("{:x}", Sha256::digest(&bytes));
            out.insert(name.to_owned(), format!("sha256:{digest} ({} bytes)", bytes.len()));
        }
    }
    Ok(out)
}

fn assert_volume(state: &Value, expected: f64, label: &str) -> Result<(), String> {
    let got = state["total_volume_mm3"].as_f64().ok_or_else(|| format!("{label}: missing total_volume_mm3"))?;
    if (got - expected).abs() > 1e-2 {
        return Err(format!("{label}: volume got {got}, expected {expected}"));
    }
    Ok(())
}

fn wait_until(cdp: &mut Cdp, label: &str, pred: impl Fn(&Value) -> bool) -> Result<Value, String> {
    let start = Instant::now();
    let mut last = Value::Null;
    while start.elapsed() < STEP_TIMEOUT {
        last = cdp.eval("window.__solidcraft_remote_proof || null")?;
        if last.is_object() && pred(&last) {
            return Ok(last);
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    Err(format!("timed out waiting for {label}; last state: {last}"))
}

fn wait_frames(cdp: &mut Cdp, delta: u64) -> Result<(), String> {
    let mut cur = cdp.eval("window.__solidcraft_remote_proof?.frame_count || 0")?.as_u64().unwrap_or(0);
    let target = cur + delta;
    let start = Instant::now();
    let mut toggle = false;
    while cur < target {
        if start.elapsed() >= STEP_TIMEOUT {
            return Err(format!("timed out waiting for frames advance (cur={cur}, target={target})"));
        }
        // eframe is reactive and sleeps when idle; nudge with a harmless top-left hover to flush a paint.
        let x = if toggle { 2.0 } else { 4.0 };
        toggle = !toggle;
        let _ = cdp.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": 2.0 }))?;
        std::thread::sleep(Duration::from_millis(40));
        cur = cdp.eval("window.__solidcraft_remote_proof?.frame_count || 0")?.as_u64().unwrap_or(cur);
    }
    Ok(())
}

fn target_center(cdp: &mut Cdp, name: &str) -> Result<(f64, f64), String> {
    let state = wait_until(cdp, &format!("target `{name}`"), |s| s["targets"][name].is_object())?;
    let t = &state["targets"][name];
    let cx = t["cx"].as_f64().ok_or_else(|| format!("target `{name}` missing cx"))?;
    let cy = t["cy"].as_f64().ok_or_else(|| format!("target `{name}` missing cy"))?;
    Ok((cx, cy))
}

fn click_target(cdp: &mut Cdp, name: &str) -> Result<(), String> {
    let (x, y) = target_center(cdp, name)?;
    let _ = cdp.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }))?;
    let _ = cdp.call("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
    let _ = cdp.call("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
    wait_frames(cdp, 2)?;
    Ok(())
}

fn replace_field_text(cdp: &mut Cdp, field_id: &str, text: &str) -> Result<(), String> {
    let target_name = format!("intent:{field_id}");
    click_target(cdp, &target_name)?;
    // Ensure eframe's hidden text agent `<input>` has taken focus before sending keystrokes.
    let active_tag = cdp.eval("document.activeElement?.tagName || ''")?;
    if active_tag.as_str() != Some("INPUT") {
        click_target(cdp, &target_name)?;
    }
    // Select all (Ctrl+A), delete, type each character, and Tab to commit.
    let _ =
        cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "modifiers": 2, "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65 }))?;
    let _ =
        cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "modifiers": 2, "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65 }))?;
    wait_frames(cdp, 1)?;
    let _ = cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Backspace", "code": "Backspace", "windowsVirtualKeyCode": 8 }))?;
    let _ = cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": "Backspace", "code": "Backspace", "windowsVirtualKeyCode": 8 }))?;
    wait_frames(cdp, 1)?;
    for ch in text.chars() {
        let s = ch.to_string();
        let _ = cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": s, "text": s, "unmodifiedText": s }))?;
        let _ = cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": s }))?;
    }
    wait_frames(cdp, 1)?;
    let _ = cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9 }))?;
    let _ = cdp.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9 }))?;
    let _ = wait_until(cdp, &format!("field `{field_id}` updated to `{text}`"), |s| {
        s["in_flight"].as_bool() == Some(false) && s["pending_count"].as_u64() == Some(0) && s["field_values"][field_id].as_str() == Some(text)
    })?;
    Ok(())
}

fn capture_screenshot(cdp: &mut Cdp, out_dir: &Path, filename: &str) -> Result<Vec<u8>, String> {
    let result = cdp.call("Page.captureScreenshot", json!({ "format": "png" }))?;
    let b64 = result["data"].as_str().ok_or("Page.captureScreenshot returned no base64 data")?;
    let bytes = decode_base64(b64)?;
    let path = out_dir.join(filename);
    fs::write(&path, &bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(bytes)
}

fn extract_rect(v: &Value) -> Result<(u32, u32, u32, u32), String> {
    let x = v["x"].as_f64().ok_or("viewport rect missing x")?.max(0.0) as u32;
    let y = v["y"].as_f64().ok_or("viewport rect missing y")?.max(0.0) as u32;
    let w = v["w"].as_f64().ok_or("viewport rect missing w")?.max(1.0) as u32;
    let h = v["h"].as_f64().ok_or("viewport rect missing h")?.max(1.0) as u32;
    Ok((x, y, w, h))
}

fn diff_viewport_png(a_png: &[u8], b_png: &[u8], rect: (u32, u32, u32, u32)) -> Result<usize, String> {
    let a = image::load_from_memory(a_png).map_err(|e| format!("decode png A: {e}"))?.to_rgba8();
    let b = image::load_from_memory(b_png).map_err(|e| format!("decode png B: {e}"))?.to_rgba8();
    if a.dimensions() != b.dimensions() {
        return Err(format!("screenshot size mismatch: {:?} vs {:?}", a.dimensions(), b.dimensions()));
    }
    let (w, h) = a.dimensions();
    let x0 = rect.0.min(w);
    let y0 = rect.1.min(h);
    let x1 = rect.0.saturating_add(rect.2).min(w);
    let y1 = rect.1.saturating_add(rect.3).min(h);
    let mut changed = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if a.get_pixel(x, y) != b.get_pixel(x, y) {
                changed += 1;
            }
        }
    }
    Ok(changed)
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return Err("invalid base64 chunk".into());
        }
        let a = val(chunk[0]).ok_or("invalid base64 byte")?;
        let b = val(chunk[1]).ok_or("invalid base64 byte")?;
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 && chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or("invalid base64 byte")?;
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 && chunk[3] != b'=' {
                let d = val(chunk[3]).ok_or("invalid base64 byte")?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

// ---- Chromium / CDP helper (reusing the repository's web_offline_test.rs pattern) ----------------

fn find_chrome() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CHROME") {
        return Some(PathBuf::from(p));
    }
    let installed = [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    if let Some(p) = installed.iter().map(PathBuf::from).find(|p| p.is_file()) {
        return Some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|d| ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"].map(|n| d.join(n)))
        .find(|p| p.is_file())
}

fn read_chrome_version(exe: &Path) -> Result<String, String> {
    let out = Command::new(exe).arg("--version").output().map_err(|e| format!("{} --version: {e}", exe.display()))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

struct Chrome {
    child: Child,
    profile: PathBuf,
}

impl Chrome {
    fn launch(exe: &Path, profile: &Path) -> Result<Chrome, String> {
        let mut c = Command::new(exe);
        c.arg("--headless=new")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-dev-shm-usage",
                "--window-size=1280,800",
                "--use-gl=angle",
                "--use-angle=swiftshader",
                "--enable-unsafe-swiftshader",
                "about:blank",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if cfg!(target_os = "linux") {
            c.arg("--no-sandbox");
        }
        let child = c.spawn().map_err(|e| format!("{}: {e}", exe.display()))?;
        Ok(Chrome { child, profile: profile.to_path_buf() })
    }

    fn connect(&self) -> Result<Cdp, String> {
        let port = self.port()?;
        let list: Value = serde_json::from_slice(&cdp_http(port, "GET", "/json/list")?).map_err(|e| format!("/json/list: {e}"))?;
        let page = list.as_array().and_then(|l| l.iter().find(|t| t["type"] == "page")).ok_or("Chrome has no page to drive")?;
        Cdp::to_target(port, page)
    }

    fn port(&self) -> Result<u16, String> {
        let t = Instant::now();
        loop {
            let file = fs::read_to_string(self.profile.join("DevToolsActivePort")).unwrap_or_default();
            if let Some(port) = file.lines().next().and_then(|l| l.trim().parse::<u16>().ok()) {
                return Ok(port);
            }
            if t.elapsed() > Duration::from_secs(30) {
                return Err("Chrome did not start its DevTools server within 30 s".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cdp_http(port: u16, method: &str, path: &str) -> Result<Vec<u8>, String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("DevTools: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").map_err(|e| format!("DevTools: {e}"))?;
    let mut r = BufReader::new(s);
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        r.read_line(&mut line).map_err(|e| format!("DevTools: {e}"))?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().map_err(|_| "DevTools: bad Content-Length")?;
        }
    }
    let mut body = vec![0u8; length];
    r.read_exact(&mut body).map_err(|e| format!("DevTools: {e}"))?;
    Ok(body)
}

struct Cdp {
    stream: TcpStream,
    next: u64,
}

impl Cdp {
    fn to_target(port: u16, target: &Value) -> Result<Cdp, String> {
        let ws = target["webSocketDebuggerUrl"].as_str().ok_or("DevTools target missing webSocketDebuggerUrl")?;
        let path = ws.split_once("//").and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..])).ok_or("bad DevTools URL")?;
        Cdp::connect(port, path)
    }

    fn connect(port: u16, path: &str) -> Result<Cdp, String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("DevTools: {e}"))?;
        stream.set_read_timeout(Some(STEP_TIMEOUT)).map_err(|e| e.to_string())?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: c29saWRjcmFmdC10ZXN0IQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .map_err(|e| format!("DevTools: {e}"))?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).map_err(|e| format!("DevTools handshake: {e}"))?;
            head.push(byte[0]);
            if head.len() > 8192 {
                return Err("DevTools handshake: no end of headers".into());
            }
        }
        if !head.starts_with(b"HTTP/1.1 101") {
            return Err(format!("DevTools handshake refused: {}", String::from_utf8_lossy(&head)));
        }
        Ok(Cdp { stream, next: 0 })
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        const MASK: [u8; 4] = [0x5a, 0x17, 0xc3, 0x8e];
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= 0xffff => {
                frame.push(0x80 | 126);
                frame.extend((n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend((n as u64).to_be_bytes());
            }
        }
        frame.extend(MASK);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ MASK[i % 4]));
        self.stream.write_all(&frame).map_err(|e| format!("DevTools: {e}"))
    }

    fn recv(&mut self) -> Result<String, String> {
        let mut message = Vec::new();
        loop {
            let mut h = [0u8; 2];
            self.stream.read_exact(&mut h).map_err(|e| format!("DevTools recv: {e}"))?;
            let (fin, opcode) = (h[0] & 0x80 != 0, h[0] & 0x0f);
            let len = match h[1] & 0x7f {
                126 => {
                    let mut b = [0u8; 2];
                    self.stream.read_exact(&mut b).map_err(|e| format!("DevTools: {e}"))?;
                    u64::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.stream.read_exact(&mut b).map_err(|e| format!("DevTools: {e}"))?;
                    u64::from_be_bytes(b)
                }
                n => u64::from(n),
            };
            if len > 64 << 20 {
                return Err("DevTools: message too large".into());
            }
            let mut mask = [0u8; 4];
            if h[1] & 0x80 != 0 {
                self.stream.read_exact(&mut mask).map_err(|e| format!("DevTools: {e}"))?;
            }
            let mut payload = vec![0u8; len as usize];
            self.stream.read_exact(&mut payload).map_err(|e| format!("DevTools: {e}"))?;
            payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
            match opcode {
                0x8 => return Err("DevTools closed the connection".into()),
                0x9 => self.send_frame(0xa, &payload)?,
                0x0..=0x2 => {
                    message.extend(payload);
                    if fin {
                        return String::from_utf8(message).map_err(|e| format!("DevTools: {e}"));
                    }
                }
                _ => {}
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        self.send_frame(0x1, json!({ "id": id, "method": method, "params": params }).to_string().as_bytes())?;
        loop {
            let reply: Value = serde_json::from_str(&self.recv()?).map_err(|e| format!("DevTools JSON: {e}"))?;
            if reply["id"] == id {
                if let Some(e) = reply.get("error") {
                    return Err(format!("{method}: {e}"));
                }
                return Ok(reply["result"].clone());
            }
        }
    }

    fn eval(&mut self, expr: &str) -> Result<Value, String> {
        let r = self.call("Runtime.evaluate", json!({ "expression": expr, "awaitPromise": true, "returnByValue": true }))?;
        if let Some(e) = r.get("exceptionDetails") {
            return Err(e["exception"]["description"].as_str().unwrap_or("JS exception").to_owned());
        }
        Ok(r["result"]["value"].clone())
    }
}
