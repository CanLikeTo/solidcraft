//! Thin engine-free browser entry point for SolidCraft server mode (M0/T02 proof).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]
#![allow(clippy::disallowed_methods)]

struct App(solidcraft_remote_web::RemoteProofApp);

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.show(ui);
    }
}

fn app(cc: &eframe::CreationContext<'_>) -> App {
    App(solidcraft_remote_web::RemoteProofApp::new(&cc.egui_ctx, cc.wgpu_render_state.as_ref()))
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> eframe::Result {
    solidcraft_remote_web::install_tables();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SolidCraft Remote Proof")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native("SolidCraft Remote Proof", options, Box::new(|cc| Ok(Box::new(app(cc)))))
}

#[cfg(target_arch = "wasm32")]
fn main() {
    use wasm_bindgen::JsCast as _;
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    solidcraft_remote_web::install_tables();
    wasm_bindgen_futures::spawn_local(async {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
        let Some(canvas) = document.get_element_by_id("remote_canvas").and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok()) else {
            log::error!("missing <canvas id=\"remote_canvas\">");
            return;
        };
        let mut options = eframe::WebOptions::default();
        let query = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
        if query.contains("webgl")
            && let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup
        {
            create.instance_descriptor.backends = eframe::wgpu::Backends::GL;
        }
        let result = eframe::WebRunner::new().start(canvas, options, Box::new(|cc| Ok(Box::new(app(cc))))).await;
        if let Some(loading) = document.get_element_by_id("remote_loading") {
            match result {
                Ok(()) => loading.remove(),
                Err(e) => loading.set_inner_html(&format!(
                    "<p>SolidCraft Remote Proof failed to start: {e:?}</p><p>A browser with WebGPU or WebGL2 is required.</p>"
                )),
            }
        }
    });
}
