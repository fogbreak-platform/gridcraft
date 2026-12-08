use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, MountLifecycleState, MountOptions, MountRegistry,
    PanelSlice, ReadbackVerifiedReceipt, SliceApp,
};
use fogbreak_craft_theme::EmbeddedChrome;
use gridcraft_core::{CellRef, RangeRef};
use gridcraft_engine::Session;
use gridcraft_model::Sheet;
use gridcraft_ui_egui::{Chrome, ControlRequest, Inbox, Services, SheetApp};
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::HtmlCanvasElement;

use crate::host_bridge::{
    ActionQueue, ENGINE_ID, ExportResult, HostAction, HostContext, deliver_save, emit_dirty,
    emit_failed, emit_ready, emit_theme, install_host_rpc, js_from_json, json_from_js,
    listen_open_and_theme, sleep_ms, spawn_rpc_promise,
};
use crate::theme;

const LOADING_ID: &str = "fogbreak_loading";

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

thread_local! {
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static WGPU_INIT_BUSY: RefCell<bool> = const { RefCell::new(false) };
    static SHARED_GRID: RefCell<Option<Rc<RefCell<SharedGridState>>>> = const { RefCell::new(None) };
}

fn normalize_grid_slice(slice: PanelSlice) -> PanelSlice {
    match slice {
        PanelSlice::Full | PanelSlice::Spreadsheet | PanelSlice::Inspector | PanelSlice::Toolbar => {
            slice
        }
        _ => PanelSlice::Full,
    }
}

fn query_string() -> String {
    web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
}

async fn shared_wgpu_existing(
    canvas: &HtmlCanvasElement,
    webgl_only: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    while WGPU_INIT_BUSY.with(|b| *b.borrow()) {
        sleep_ms(4).await;
    }
    if let Some(existing) = SHARED_WGPU.with(|cell| cell.borrow().clone()) {
        return Ok(existing);
    }
    WGPU_INIT_BUSY.with(|b| *b.borrow_mut() = true);
    let res = init_wgpu_existing(canvas, webgl_only).await;
    WGPU_INIT_BUSY.with(|b| *b.borrow_mut() = false);
    if let Ok(ref existing) = res {
        SHARED_WGPU.with(|cell| *cell.borrow_mut() = Some(existing.clone()));
    }
    res
}

async fn init_wgpu_existing(
    canvas: &HtmlCanvasElement,
    webgl_only: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    let mut backends = if webgl_only {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL
    };
    if backends.contains(eframe::wgpu::Backends::BROWSER_WEBGPU) {
        let is_secure = web_sys::window().is_some_and(|w| w.is_secure_context());
        if !is_secure {
            backends.remove(eframe::wgpu::Backends::BROWSER_WEBGPU);
        }
    }
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends,
        flags: eframe::wgpu::InstanceFlags::from_build_config(),
        backend_options: eframe::wgpu::BackendOptions::default(),
        memory_budget_thresholds: eframe::wgpu::MemoryBudgetThresholds::default(),
        display: Some(Box::new(WebDisplay)),
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| format!("failed to request wgpu adapter: {e}"))?;
    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: 8192,
        ..base_limits
    }
    .or_worse_values_from(&adapter.limits());
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-grid shared wgpu device"),
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;
    drop(surface);
    Ok(eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    })
}

pub struct SharedGridState {
    pub app: Option<Rc<RefCell<SheetApp>>>,
    pub inbox: Inbox,
    pub registry: MountRegistry,
    pub runners: HashMap<String, eframe::WebRunner>,
    pub canvases: HashMap<String, HtmlCanvasElement>,
    pub contexts: HashMap<String, egui::Context>,
    pub req_tx: Sender<ControlRequest>,
    pub req_rx: Option<Receiver<ControlRequest>>,
    pub actions: ActionQueue,
    pub dark_state: Arc<Mutex<bool>>,
    pub last_dirty: bool,
    pub revision: u64,
    pub last_verb: String,
    pub initializing: bool,
    pub rpc_installed: bool,
}

impl SharedGridState {
    fn new(dark: bool) -> Self {
        let (req_tx, req_rx) = channel();
        Self {
            app: None,
            inbox: Inbox::default(),
            registry: MountRegistry::default(),
            runners: HashMap::new(),
            canvases: HashMap::new(),
            contexts: HashMap::new(),
            req_tx,
            req_rx: Some(req_rx),
            actions: ActionQueue::default(),
            dark_state: Arc::new(Mutex::new(dark)),
            last_dirty: false,
            revision: 1,
            last_verb: String::from("init"),
            initializing: false,
            rpc_installed: false,
        }
    }

    fn is_logic_owner(&self, handle_id: &str) -> bool {
        self.registry
            .active_handles()
            .into_iter()
            .find(|r| r.state == MountLifecycleState::Mounted)
            .is_some_and(|r| r.handle_id == handle_id)
    }

    fn bump_revision(&mut self, verb: &str) {
        self.revision = self.revision.saturating_add(1);
        self.last_verb = verb.to_string();
    }
}

fn get_or_create_shared(dark: bool) -> Rc<RefCell<SharedGridState>> {
    SHARED_GRID.with(|cell| {
        if let Some(existing) = cell.borrow().as_ref() {
            return Rc::clone(existing);
        }
        let created = Rc::new(RefCell::new(SharedGridState::new(dark)));
        *cell.borrow_mut() = Some(Rc::clone(&created));
        created
    })
}

struct GridSliceView {
    shared: Rc<RefCell<SharedGridState>>,
    handle_id: String,
    slice: PanelSlice,
    embedded: bool,
}

impl SliceApp for GridSliceView {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or(self.slice, |r| r.panel_slice)
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        let normalized = normalize_grid_slice(slice);
        self.slice = normalized;
        let _ = self.shared.borrow_mut().registry.set_panel_slice(&self.handle_id, normalized);
    }

    fn embedded_chrome(&self) -> bool {
        self.embedded
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.embedded = embedded;
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        hit_test_shared(&self.shared, query, self.panel_slice())
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        readback_receipt_shared(&self.shared, verb)
    }
}

fn boxes_intersect(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2].max(0.0);
    let ay1 = a[1] + a[3].max(0.0);
    let bx1 = b[0] + b[2].max(0.0);
    let by1 = b[1] + b[3].max(0.0);
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

fn sheet_cell_origin(sheet: &Sheet, col: u32, row: u32) -> (f32, f32) {
    let mut x = 0.0f32;
    for c in 0..col.min(64) {
        x += sheet.col_width(c);
    }
    let mut y = 0.0f32;
    for r in 0..row.min(128) {
        y += sheet.row_height(r);
    }
    (x, y)
}

fn range_norm_bounds(sheet: &Sheet, r: RangeRef, view_w: f32, view_h: f32) -> [f32; 4] {
    let (x0, y0) = sheet_cell_origin(sheet, r.start.col, r.start.row);
    let (x1, y1) = sheet_cell_origin(sheet, r.end.col + 1, r.end.row + 1);
    let vw = view_w.max(1.0);
    let vh = view_h.max(1.0);
    [
        (x0 / vw).clamp(0.0, 1.0),
        (y0 / vh).clamp(0.0, 1.0),
        ((x1 - x0).max(1.0) / vw).clamp(0.0, 1.0),
        ((y1 - y0).max(1.0) / vh).clamp(0.0, 1.0),
    ]
}

fn cell_at_norm(sheet: &Sheet, nx: f32, ny: f32, view_w: f32, view_h: f32) -> CellRef {
    let target_x = (nx.clamp(0.0, 1.0) * view_w).max(0.0);
    let target_y = (ny.clamp(0.0, 1.0) * view_h).max(0.0);
    let mut acc_x = 0.0f32;
    let mut col = 0u32;
    for c in 0..64u32 {
        acc_x += sheet.col_width(c).max(1.0);
        col = c;
        if acc_x >= target_x {
            break;
        }
    }
    let mut acc_y = 0.0f32;
    let mut row = 0u32;
    for r in 0..128u32 {
        acc_y += sheet.row_height(r).max(1.0);
        row = r;
        if acc_y >= target_y {
            break;
        }
    }
    CellRef::new(row, col)
}

pub fn hit_test_shared(
    shared: &Rc<RefCell<SharedGridState>>,
    query: &HitTestBox,
    default_slice: PanelSlice,
) -> HitTestResult {
    let slice = query.panel_slice.unwrap_or(default_slice);
    let qbox = [query.x, query.y, query.width, query.height];
    let mut hits = Vec::new();
    let app_opt = shared.borrow().app.as_ref().map(Rc::clone);
    if let Some(app_rc) = app_opt
        && let Ok(app) = app_rc.try_borrow()
        && let Some(doc) = app.session.active()
        && let Some(sheet) = doc.wb.sheet(doc.sheet_index())
    {
        let (view_w, view_h) = app
            .grid
            .cells_rect
            .map_or((sheet.default_col_width * 12.0, sheet.default_row_height * 28.0), |r| {
                (r.width().max(1.0), r.height().max(1.0))
            });

        for chart in &sheet.charts {
            let (cx, cy) = sheet_cell_origin(sheet, chart.anchor.cell.col, chart.anchor.cell.row);
            let bounds = [
                ((cx + chart.anchor.dx) / view_w).clamp(0.0, 1.0),
                ((cy + chart.anchor.dy) / view_h).clamp(0.0, 1.0),
                (chart.anchor.width.max(1.0) / view_w).clamp(0.0, 1.0),
                (chart.anchor.height.max(1.0) / view_h).clamp(0.0, 1.0),
            ];
            if boxes_intersect(bounds, qbox) {
                hits.push(HitTarget {
                    node_id: format!("chart:{}", chart.id),
                    kind: "chart".to_string(),
                    label: chart
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("Chart {}", chart.id)),
                    bounds_norm: bounds,
                    metadata: json!({
                        "chartId": chart.id,
                        "sheet": sheet.name,
                        "seriesCount": chart.series.len(),
                    }),
                });
            }
        }

        let c0 = cell_at_norm(sheet, qbox[0], qbox[1], view_w, view_h);
        let c1 = cell_at_norm(sheet, qbox[0] + qbox[2], qbox[1] + qbox[3], view_w, view_h);
        let query_range = RangeRef::new(c0, c1);
        let qrange_bounds = range_norm_bounds(sheet, query_range, view_w, view_h);
        let range_label = if query_range.is_single() {
            query_range.start.a1()
        } else {
            format!("{}:{}", query_range.start.a1(), query_range.end.a1())
        };
        hits.push(HitTarget {
            node_id: format!("range:{}:{}", sheet.name, range_label),
            kind: "cell_range".to_string(),
            label: range_label,
            bounds_norm: qrange_bounds,
            metadata: json!({
                "sheet": sheet.name,
                "startRow": query_range.start.row,
                "startCol": query_range.start.col,
                "endRow": query_range.end.row,
                "endCol": query_range.end.col,
            }),
        });

        for (idx, sel_range) in doc.selection.ranges.iter().enumerate() {
            let bounds = range_norm_bounds(sheet, *sel_range, view_w, view_h);
            if boxes_intersect(bounds, qbox) {
                let lbl = format!("{}:{}", sel_range.start.a1(), sel_range.end.a1());
                hits.push(HitTarget {
                    node_id: format!("selection:{idx}:{lbl}"),
                    kind: "selection_range".to_string(),
                    label: lbl,
                    bounds_norm: bounds,
                    metadata: json!({ "sheet": sheet.name, "index": idx }),
                });
            }
        }
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: slice,
        bbox_norm: qbox,
        hits,
    }
}

pub fn readback_receipt_shared(
    shared: &Rc<RefCell<SharedGridState>>,
    verb: &str,
) -> ReadbackVerifiedReceipt {
    let st = shared.borrow();
    let mut failing = Vec::new();
    let app_opt = st.app.as_ref().map(Rc::clone);
    let rev = st.revision;
    drop(st);
    if let Some(app_rc) = app_opt {
        if let Ok(app) = app_rc.try_borrow() {
            if app.session.active().is_none() {
                failing.push("gridcraft session has no active workbook".to_string());
            }
        } else {
            failing.push("gridcraft app state currently borrowed".to_string());
        }
    } else {
        failing.push("gridcraft app not initialized".to_string());
    }
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision: rev,
        checksum_sha256: None,
    }
}

fn export_mime(format: &str) -> &'static str {
    match format {
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xlsm" => "application/vnd.ms-excel.sheet.macroEnabled.12",
        "xltx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
        "xltm" => "application/vnd.ms-excel.template.macroEnabled.12",
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "tsv" | "txt" => "text/tab-separated-values",
        "html" => "text/html",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn normalize_export_name(name: Option<String>, format: &str, title: &str) -> String {
    let stem = title.trim();
    let fallback_stem = if stem.is_empty() { "Workbook" } else { stem };
    let base = name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{fallback_stem}.{format}"));
    if base.ends_with(&format!(".{format}")) {
        base
    } else {
        format!("{base}.{format}")
    }
}

fn perform_export(app: &mut SheetApp, format: &str, name: Option<String>) -> Result<ExportResult, String> {
    app.store_view_state();
    let title = app
        .session
        .active()
        .map(|d| d.display_title())
        .unwrap_or_else(|| "Workbook".to_string());
    let doc_name = normalize_export_name(name, format, &title);
    let bytes = if format == "pdf" {
        let res = app.session.run("file.exportPdf", json!({}))?;
        let b64 = res
            .get("base64")
            .and_then(Value::as_str)
            .ok_or_else(|| "PDF export returned no payload".to_string())?;
        gridcraft_engine::io::base64_decode(b64).ok_or_else(|| "invalid base64 PDF payload".to_string())?
    } else {
        let doc = app.session.active().ok_or_else(|| "no active workbook".to_string())?;
        gridcraft_engine::io::save_bytes(&doc.wb, &doc_name).map_err(|e| e.to_string())?
    };
    Ok(ExportResult {
        name: doc_name,
        mime: export_mime(format).to_string(),
        bytes,
    })
}

fn build_services(inbox: Inbox, ctx: egui::Context, canvas: HtmlCanvasElement) -> Services {
    let open_inbox = inbox.clone();
    let open_ctx = ctx.clone();
    let picture_ctx = ctx;
    let save_canvas = canvas;
    Services {
        open_async: Some(Box::new(move || {
            let inbox = open_inbox.clone();
            let ctx = open_ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .add_filter(
                        "Spreadsheets",
                        &["xlsx", "xlsm", "xls", "xlsb", "ods", "csv", "tsv", "txt", "slk", "json"],
                    )
                    .pick_file()
                    .await
                else {
                    return;
                };
                let bytes = file.read().await;
                inbox.lock().unwrap_or_else(|e| e.into_inner()).push((file.file_name(), bytes));
                ctx.request_repaint();
            });
        })),
        pick_picture_async: Some(Box::new(move |inbox| {
            let ctx = picture_ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .add_filter("Pictures (PNG, JPEG)", &["png", "jpg", "jpeg"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let bytes = file.read().await;
                inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((file.file_name(), bytes));
                ctx.request_repaint();
            });
        })),
        download: Some(Box::new(move |name: &str, bytes: &[u8]| {
            deliver_save(&save_canvas, name, false, bytes);
        })),
        open_url: Some(Box::new(|url: &str| {
            if let Some(w) = web_sys::window()
                && let gridcraft_engine::links::LinkKind::External(url) = gridcraft_engine::links::classify(url)
            {
                let _ = w.open_with_url_and_target_and_features(&url, "_blank", "noopener,noreferrer");
            }
        })),
        inbox: Some(inbox),
        ..Default::default()
    }
}

fn init_single_grid_app(
    cc: &eframe::CreationContext<'_>,
    canvas: &HtmlCanvasElement,
    shared: &Rc<RefCell<SharedGridState>>,
    chrome: EmbeddedChrome,
) -> Rc<RefCell<SheetApp>> {
    if let Some(app) = shared.borrow().app.clone() {
        let dark = *shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        theme::apply_palette(&cc.egui_ctx, dark);
        return app;
    }

    gridcraft_ui_egui::framework::install_headless(&cc.egui_ctx);
    let dark = *shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
    let inbox = shared.borrow().inbox.clone();
    let mut session = Session::new();
    let q = query_string();
    if let Some(name) = q.split(['?', '&']).find_map(|kv| kv.strip_prefix("sample=")) {
        let _ = session.execute("file.new", json!({ "sample": name }));
    } else if q.contains("sample") {
        let _ = session.execute("file.new", json!({ "sample": "sales" }));
    }
    let services = build_services(inbox, cc.egui_ctx.clone(), canvas.clone());
    let mut app = SheetApp::new(session, services);
    app.ui.dark = dark;
    app.ui.system_theme = false;
    if chrome.suppress_native_menus() {
        app.chrome = Chrome {
            title_bar: false,
            file_tab: false,
        };
    }
    let browser = gridcraft_ui_egui::i18n::Language::system();
    if !matches!(
        browser,
        gridcraft_ui_egui::i18n::Language::Zh
            | gridcraft_ui_egui::i18n::Language::Ja
            | gridcraft_ui_egui::i18n::Language::Ko
    ) {
        app.ui.language = browser;
    }
    SheetApp::setup_context_for_language(&cc.egui_ctx, dark, app.ui.language);
    theme::apply_palette(&cc.egui_ctx, dark);
    theme::sync_document_theme(dark);
    app.control_rx = shared.borrow_mut().req_rx.take();

    let last_dirty = app.session.active().is_some_and(|d| d.is_dirty());
    let app_rc = Rc::new(RefCell::new(app));
    {
        let mut st = shared.borrow_mut();
        st.app = Some(Rc::clone(&app_rc));
        st.last_dirty = last_dirty;
    }
    app_rc
}

struct WebSliceShell {
    handle_id: String,
    shared: Rc<RefCell<SharedGridState>>,
    app: Rc<RefCell<SheetApp>>,
    inbox: Inbox,
    canvas: HtmlCanvasElement,
    chrome: EmbeddedChrome,
}

impl WebSliceShell {
    fn handle_actions(&self, ctx: &egui::Context, app: &mut SheetApp) {
        let actions = self.shared.borrow().actions.drain();
        for action in actions {
            match action {
                HostAction::SetTheme(dark) => {
                    *self.shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner()) = dark;
                    app.ui.dark = dark;
                    app.ui.system_theme = false;
                    theme::apply_palette(ctx, dark);
                    theme::sync_document_theme(dark);
                    emit_theme(&self.canvas, dark);
                    self.shared.borrow_mut().bump_revision("theme.set");
                }
                HostAction::Export {
                    format,
                    name,
                    deliver_save: do_save,
                    slot,
                } => {
                    let result = perform_export(app, &format, name);
                    if do_save
                        && let Ok(ref res) = result
                    {
                        deliver_save(&self.canvas, &res.name, false, &res.bytes);
                    }
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    self.shared.borrow_mut().bump_revision("io.export");
                }
            }
        }
    }

    fn render_inspector(app: &mut SheetApp, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Grid Inspector");
            ui.separator();
            if let Some(doc) = app.session.active() {
                let sheet_name = doc
                    .wb
                    .sheet(doc.sheet_index())
                    .map_or("Sheet1", |s| s.name.as_str());
                let active_cell = doc.selection.active.a1();
                let range = doc.selection.current();
                let range_str = format!("{}:{}", range.start.a1(), range.end.a1());
                let charts = doc.wb.sheet(doc.sheet_index()).map_or(0, |s| s.charts.len());
                ui.label(format!("Workbook: {}", doc.display_title()));
                ui.label(format!("Sheet: {sheet_name}"));
                ui.label(format!("Active Cell: {active_cell}"));
                ui.label(format!("Selection: {range_str}"));
                ui.label(format!("Charts: {charts}"));
                ui.label(format!("Dirty: {}", doc.is_dirty()));
            } else {
                ui.label("No active workbook");
            }
            ui.separator();
            if ui.button("Recalculate").clicked() {
                let _ = app.session.run("formulas.calculateNow", json!({}));
            }
        });
    }
}

impl eframe::App for WebSliceShell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        for f in dropped {
            let inbox = self.inbox.clone();
            let ctx = ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let name = f
                    .path()
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "dropped.xlsx".into());
                if let Ok(bytes) = f.bytes_async().await {
                    inbox.lock().unwrap_or_else(|e| e.into_inner()).push((name, bytes));
                    ctx.request_repaint();
                }
            });
        }
        let is_owner = self.shared.borrow().is_logic_owner(&self.handle_id);
        let dark = *self.shared.borrow().dark_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut app) = self.app.try_borrow_mut() {
            if self.chrome.suppress_native_menus() {
                app.chrome = Chrome {
                    title_bar: false,
                    file_tab: false,
                };
                app.backstage = None;
            }
            if is_owner {
                self.handle_actions(ctx, &mut app);
                app.logic(ctx);
                app.close_path(ctx);
                let dirty = app.session.active().is_some_and(|d| d.is_dirty());
                let changed = {
                    let mut st = self.shared.borrow_mut();
                    if dirty != st.last_dirty {
                        st.last_dirty = dirty;
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    emit_dirty(&self.canvas, dirty);
                }
            }
        }
        if ctx.global_style().visuals.dark_mode != dark {
            theme::apply_palette(ctx, dark);
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if ctx.input(|i| i.focused) {
            let _ = self.shared.borrow_mut().registry.focus_viewport(&self.handle_id);
        }
        if let Ok(mut app) = self.app.try_borrow_mut() {
            app.raw_input_hook(ctx, raw);
            app.before_input(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let slice = self
            .shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or(PanelSlice::Full, |r| r.panel_slice);
        let Ok(mut app) = self.app.try_borrow_mut() else {
            return;
        };
        match slice {
            PanelSlice::Full => app.ui(ui),
            PanelSlice::Spreadsheet => {
                gridcraft_ui_egui::formula_bar::show(&mut app, ui);
                gridcraft_ui_egui::tabs::sheet_tabs(&mut app, ui);
                egui::CentralPanel::default().show(ui, |ui| {
                    gridcraft_ui_egui::grid::show(&mut app, ui);
                });
            }
            PanelSlice::Toolbar => {
                gridcraft_ui_egui::ribbon::show(&mut app, ui);
                egui::CentralPanel::default().show(ui, |_ui| {});
            }
            PanelSlice::Inspector => Self::render_inspector(&mut app, ui),
            _ => app.ui(ui),
        }
    }
}

fn make_host_ctx(
    shared: &Rc<RefCell<SharedGridState>>,
    canvas: &HtmlCanvasElement,
    ctx: &egui::Context,
) -> HostContext {
    let st = shared.borrow();
    let shared_hit = Rc::clone(shared);
    let shared_rb = Rc::clone(shared);
    HostContext {
        canvas: canvas.clone(),
        ctx: ctx.clone(),
        requests: st.req_tx.clone(),
        inbox: st.inbox.clone(),
        actions: st.actions.clone(),
        dark_state: st.dark_state.clone(),
        on_hit_test: Some(Rc::new(move |query| {
            let slice = query.panel_slice.unwrap_or(PanelSlice::Full);
            hit_test_shared(&shared_hit, &query, slice)
        })),
        on_readback: Some(Rc::new(move |verb| readback_receipt_shared(&shared_rb, verb))),
    }
}

async fn start_runner_on_canvas(
    shared: &Rc<RefCell<SharedGridState>>,
    handle_id: &str,
    canvas: &HtmlCanvasElement,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) -> Result<(), String> {
    let existing = shared_wgpu_existing(canvas, webgl_only).await?;
    let mut options = eframe::WebOptions::default();
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);

    let shared_c = Rc::clone(shared);
    let handle_c = handle_id.to_string();
    let canvas_c = canvas.clone();
    let runner = eframe::WebRunner::new();
    let runner_clone = runner.clone();
    runner
        .start(
            canvas.clone(),
            options,
            Box::new(move |cc| {
                let app = init_single_grid_app(cc, &canvas_c, &shared_c, chrome);
                let ctx = cc.egui_ctx.clone();
                let host_ctx = make_host_ctx(&shared_c, &canvas_c, &ctx);
                listen_open_and_theme(&host_ctx);
                let inbox = {
                    let mut st = shared_c.borrow_mut();
                    st.contexts.insert(handle_c.clone(), ctx);
                    st.canvases.insert(handle_c.clone(), canvas_c.clone());
                    if !st.rpc_installed {
                        st.rpc_installed = true;
                        install_host_rpc(host_ctx);
                    }
                    st.inbox.clone()
                };
                Ok(Box::new(WebSliceShell {
                    handle_id: handle_c,
                    shared: Rc::clone(&shared_c),
                    app,
                    inbox,
                    canvas: canvas_c,
                    chrome,
                }))
            }),
        )
        .await
        .map_err(|e| format!("{e:?}"))?;

    shared
        .borrow_mut()
        .runners
        .insert(handle_id.to_string(), runner_clone);
    Ok(())
}

fn sync_js_handle_fields(obj: &js_sys::Object, shared: &Rc<RefCell<SharedGridState>>, handle_id: &str) {
    if let Some(rec) = shared.borrow().registry.get(handle_id) {
        let state_str = match rec.state {
            MountLifecycleState::Mounted => "mounted",
            MountLifecycleState::Parked => "parked",
            MountLifecycleState::Disposed => "disposed",
        };
        let _ = js_sys::Reflect::set(obj, &"panelSlice".into(), &rec.panel_slice.as_str().into());
        let _ = js_sys::Reflect::set(obj, &"state".into(), &state_str.into());
    }
}

fn set_handle_fn0(obj: &js_sys::Object, name: &str, f: impl Fn() -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn() -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn1(obj: &js_sys::Object, name: &str, f: impl Fn(JsValue) -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn2(obj: &js_sys::Object, name: &str, f: impl Fn(JsValue, JsValue) -> JsValue + 'static) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue, JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn set_handle_fn3(
    obj: &js_sys::Object,
    name: &str,
    f: impl Fn(JsValue, JsValue, JsValue) -> JsValue + 'static,
) {
    let cb = Closure::wrap(Box::new(f) as Box<dyn Fn(JsValue, JsValue, JsValue) -> JsValue>);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref());
    cb.forget();
}

fn build_js_mount_handle(
    shared: Rc<RefCell<SharedGridState>>,
    handle_id: String,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) -> JsValue {
    let obj = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&obj, &"handleId".into(), &handle_id.clone().into());
    let _ = js_sys::Reflect::set(&obj, &"engineId".into(), &ENGINE_ID.into());
    let _ = js_sys::Reflect::set(&obj, &"wgpuSetup".into(), &"existing".into());
    let _ = js_sys::Reflect::set(&obj, &"requiresCoopCoep".into(), &false.into());
    let _ = js_sys::Reflect::set(&obj, &"embeddedChrome".into(), &chrome.enabled.into());
    sync_js_handle_fields(&obj, &shared, &handle_id);

    install_handle_lifecycle(&obj, &shared, &handle_id, chrome, webgl_only);
    install_handle_rpc(&obj, &shared, &handle_id);
    obj.into()
}

fn install_handle_lifecycle(
    obj: &js_sys::Object,
    shared: &Rc<RefCell<SharedGridState>>,
    handle_id: &str,
    chrome: EmbeddedChrome,
    webgl_only: bool,
) {
    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn0(obj, "park", move || {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = s.borrow_mut();
                st.registry.park(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn1(obj, "resume", move |next_canvas| {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let canvas = next_canvas
                .dyn_into::<HtmlCanvasElement>()
                .ok()
                .or_else(|| s.borrow().canvases.get(&hid).cloned())
                .ok_or_else(|| js_sys::Error::new("missing canvas for resume"))?;
            s.borrow_mut().registry.resume(&hid);
            start_runner_on_canvas(&s, &hid, &canvas, chrome, webgl_only)
                .await
                .map_err(|e| js_sys::Error::new(&e))?;
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn3(obj, "resize", move |w_val, h_val, dpr_val| {
        let w = w_val.as_f64().unwrap_or(0.0) as f32;
        let h = h_val.as_f64().unwrap_or(0.0) as f32;
        let dpr = dpr_val.as_f64().unwrap_or(1.0) as f32;
        let mut st = s.borrow_mut();
        st.registry.resize(&hid, w, h, dpr);
        if let Some(ctx) = st.contexts.get(&hid) {
            ctx.request_repaint();
        }
        JsValue::UNDEFINED
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn1(obj, "setPanelSlice", move |slice_val| {
        let raw = slice_val.as_string().unwrap_or_default();
        let slice = normalize_grid_slice(PanelSlice::parse(&raw).unwrap_or(PanelSlice::Full));
        {
            let mut st = s.borrow_mut();
            st.registry.set_panel_slice(&hid, slice);
            if let Some(ctx) = st.contexts.get(&hid) {
                ctx.request_repaint();
            }
        }
        sync_js_handle_fields(&obj_c, &s, &hid);
        JsValue::UNDEFINED
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    let obj_c = obj.clone();
    set_handle_fn0(obj, "dispose", move || {
        let s = Rc::clone(&s);
        let hid = hid.clone();
        let obj_c = obj_c.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = s.borrow_mut();
                st.registry.dispose(&hid);
                st.contexts.remove(&hid);
                st.canvases.remove(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            sync_js_handle_fields(&obj_c, &s, &hid);
            Ok(JsValue::UNDEFINED)
        })
        .into()
    });
}

fn install_handle_rpc(
    obj: &js_sys::Object,
    shared: &Rc<RefCell<SharedGridState>>,
    handle_id: &str,
) {
    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn2(obj, "execute", move |cmd, params| {
        let st = s.borrow();
        let (Some(canvas), Some(ctx)) = (
            st.canvases.get(&hid).cloned(),
            st.contexts.get(&hid).cloned(),
        ) else {
            return js_sys::Promise::reject(&js_sys::Error::new("handle is parked or disposed")).into();
        };
        drop(st);
        let host = make_host_ctx(&s, &canvas, &ctx);
        let p = json!({
            "command": cmd.as_string().unwrap_or_default(),
            "params": json_from_js(&params),
        });
        s.borrow_mut().bump_revision("execute");
        spawn_rpc_promise(host, "execute".to_string(), p, JsValue::NULL).into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn2(obj, "rpc", move |method_val, params| {
        let method = method_val.as_string().unwrap_or_default();
        let p = json_from_js(&params);
        if method == "selection.hitTest" {
            let slice = s
                .borrow()
                .registry
                .get(&hid)
                .map_or(PanelSlice::Full, |r| r.panel_slice);
            let query = crate::host_bridge::parse_hit_test_box(&p);
            let res = hit_test_shared(&s, &query, slice);
            let val = js_from_json(&serde_json::to_value(res).unwrap_or(Value::Null));
            return js_sys::Promise::resolve(&val).into();
        }
        if method == "beforeStop.readbackReceipt" {
            let verb = p.get("verb").and_then(Value::as_str).unwrap_or("batch");
            let receipt = readback_receipt_shared(&s, verb);
            let val = js_from_json(&serde_json::to_value(receipt).unwrap_or(Value::Null));
            return js_sys::Promise::resolve(&val).into();
        }
        let st = s.borrow();
        let (Some(canvas), Some(ctx)) = (
            st.canvases.get(&hid).cloned(),
            st.contexts.get(&hid).cloned(),
        ) else {
            return js_sys::Promise::reject(&js_sys::Error::new("handle is parked or disposed")).into();
        };
        drop(st);
        let host = make_host_ctx(&s, &canvas, &ctx);
        if method == "io.import" || method == "open" || method == "io.export" {
            s.borrow_mut().bump_revision(&method);
        }
        spawn_rpc_promise(host, method, p, params).into()
    });

    let s = Rc::clone(shared);
    let hid = handle_id.to_string();
    set_handle_fn1(obj, "hitTest", move |params| {
        let p = json_from_js(&params);
        let slice = s
            .borrow()
            .registry
            .get(&hid)
            .map_or(PanelSlice::Full, |r| r.panel_slice);
        let query = crate::host_bridge::parse_hit_test_box(&p);
        let res = hit_test_shared(&s, &query, slice);
        js_from_json(&serde_json::to_value(res).unwrap_or(Value::Null))
    });

    let s = Rc::clone(shared);
    set_handle_fn1(obj, "readbackReceipt", move |verb_val| {
        let verb = verb_val.as_string().unwrap_or_else(|| "batch".to_string());
        let receipt = readback_receipt_shared(&s, &verb);
        js_from_json(&serde_json::to_value(receipt).unwrap_or(Value::Null))
    });
}

async fn mount_canvas_impl(canvas: HtmlCanvasElement, opts: JsValue) -> Result<JsValue, JsValue> {
    let mut mount_opts = MountOptions::from_json(&json_from_js(&opts));
    mount_opts.engine_id = ENGINE_ID.to_string();
    mount_opts.panel_slice = normalize_grid_slice(mount_opts.panel_slice);
    let chrome = if mount_opts.embedded_chrome {
        EmbeddedChrome::embedded()
    } else {
        EmbeddedChrome::standalone()
    };
    let webgl_only = query_string().contains("webgl");
    let shared = get_or_create_shared(mount_opts.dark);

    while shared.borrow().initializing {
        sleep_ms(4).await;
    }
    let needs_init = shared.borrow().app.is_none();
    if needs_init {
        shared.borrow_mut().initializing = true;
    }

    let rec = shared.borrow_mut().registry.mount(&mount_opts);
    let start_res = start_runner_on_canvas(&shared, &rec.handle_id, &canvas, chrome, webgl_only).await;
    if needs_init {
        shared.borrow_mut().initializing = false;
    }
    if let Err(err) = start_res {
        shared.borrow_mut().registry.dispose(&rec.handle_id);
        emit_failed(&canvas, &err);
        return Err(js_sys::Error::new(&err).into());
    }
    emit_ready(&canvas);
    Ok(build_js_mount_handle(shared, rec.handle_id, chrome, webgl_only))
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    wasm_bindgen_futures::future_to_promise(async move { mount_canvas_impl(canvas, opts).await })
}

pub fn boot_auto_mount(document: web_sys::Document, canvas: HtmlCanvasElement) {
    wasm_bindgen_futures::spawn_local(async move {
        let dark = theme::initial_dark_mode();
        let opts = js_from_json(&json!({
            "engineId": ENGINE_ID,
            "panelSlice": "full",
            "embeddedChrome": false,
            "dark": dark,
        }));
        let res = mount_canvas_impl(canvas.clone(), opts).await;
        if let Some(el) = document.get_element_by_id(LOADING_ID) {
            match &res {
                Ok(_) => el.remove(),
                Err(e) => el.set_inner_html(&format!("<p>Fogbreak Grid failed to start: {e:?}</p>")),
            }
        }
    });
}
