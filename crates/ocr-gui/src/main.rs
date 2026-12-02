//! Desktop GUI for `ocr-tool`.
//!
//! Release binaries use the Windows GUI subsystem so a double-click opens only
//! the app window, without a black console. Debug builds keep the console for
//! logs; diagnostics are always appended to `gui.log` (see [`gui_log`]).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod clipboard;
mod demo;
mod gui_log;
mod i18n;
mod prefs;
mod ui;

pub(crate) use i18n::Lang;

use i18n::plural;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ocr_app::download::{human_bytes, DownloadProgress, REPO_URL};
use ocr_app::runtime::{download_runtime, RuntimeComponent, RuntimeInstall, RuntimeProgress};
use ocr_app::setup::{
    model_status, pdfium_for_runtime, runtime_status, ModelStatus, PdfiumSource, RuntimeStatus,
};
use ocr_app::{download_models_cancellable, run_job, JobInput, JobOptions, JobReport};
use ocr_core::{
    default_runtime_dir, parse_detail_scales, resolve_model_dir, BlockExtraction, DetailApply,
    DetailOnCpu, DetailPass, Device, LogLevel, OutputFormat, ProgressEvent, QualityReportMode,
    QualitySettings, Rotation, MODEL_ENV,
};
use ocr_engine::{
    server_tuning, EngineConfig, OcrServer, DEFAULT_IMAGE_MAX_TOKENS, DEFAULT_MAX_TOKENS,
};
use ocr_pdf::DEFAULT_MAX_PIXELS;

fn main() -> eframe::Result<()> {
    let log_path = gui_log::init();
    gui_log::install_panic_hook();
    gui_log::write(format!(
        "ocr-tool-gui {} starting (pid {}, log {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        log_path.display()
    ));

    let lang = initial_lang();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1180.0, 840.0])
        .with_min_inner_size([1000.0, 720.0])
        .with_title(lang.title())
        // The pixel header is the title bar: no native white Windows chrome.
        // The window stays resizable, keeps its icon and appears on the taskbar.
        .with_decorations(false)
        .with_resizable(true)
        .with_taskbar(true);
    // The window/taskbar icon is separate from the icon embedded into the exe.
    match eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon-256.png")) {
        Ok(icon) => viewport = viewport.with_icon(icon),
        Err(error) => gui_log::write(format!("warning: cannot load the window icon: {error}")),
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let result = eframe::run_native(
        "ocr-tool",
        options,
        Box::new(|cc| Ok(Box::new(OcrApp::new_with_context(cc)))),
    );
    match &result {
        Ok(()) => gui_log::write("ocr-tool-gui exited normally"),
        Err(error) => {
            gui_log::write(format!("fatal: cannot start the GUI: {error:#}"));
            show_startup_error(lang, &format!("cannot start the GUI: {error:#}"), &log_path);
        }
    }
    result
}

/// Interface language before the app exists: environment override, remembered
/// choice, then the OS locale.
fn initial_lang() -> Lang {
    lang_from_prefs(&prefs::load())
}

fn lang_from_prefs(prefs: &prefs::GuiPrefs) -> Lang {
    std::env::var("OCR_GUI_LANG")
        .ok()
        .and_then(|code| Lang::from_code(&code))
        .or_else(|| prefs.lang.as_deref().and_then(Lang::from_code))
        .unwrap_or_else(Lang::detect)
}

/// A release GUI has no console, so a fatal error before the window exists is
/// reported twice: the file log keeps the full error/backtrace, and a dialog
/// names the log path.
fn show_startup_error(lang: Lang, error: &str, log_path: &Path) {
    let log_display = log_path.display();
    let description = fill(
        trf(
            lang,
            "Не удалось запустить окно.\n\n{}\n\nПолный журнал: {}",
        ),
        &[&error, &log_display],
    );
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(tr(lang, "ocr-tool — не удалось запустить"))
        .set_description(description)
        .show();
}

struct LogLine {
    text: String,
    error: bool,
}

enum Msg {
    Event(ProgressEvent),
    Done(Result<JobReport, String>),
    Download(DownloadProgress),
    DownloadDone(Result<Vec<PathBuf>, String>),
    Runtime(RuntimeProgress),
    RuntimeDone(Result<RuntimeInstall, String>),
    PreloadDone(Result<Arc<OcrServer>, String>),
}

/// Sends `Msg::Done` when the worker disappears, including a panic unwind that
/// never reaches the normal send. Without it the UI would stay in `running`.
struct DoneGuard {
    tx: Sender<Msg>,
    sent: bool,
}

impl DoneGuard {
    fn new(tx: Sender<Msg>) -> Self {
        Self { tx, sent: false }
    }

    fn finish(&mut self, result: Result<JobReport, String>) {
        let _ = self.tx.send(Msg::Done(result));
        self.sent = true;
    }
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.tx.send(Msg::Done(Err(
                "worker thread panicked before reporting a result".to_string(),
            )));
        }
    }
}

/// Same safety net for the download thread: a panic must leave `downloading`
/// instead of freezing the setup panel.
struct DownloadGuard {
    tx: Sender<Msg>,
    sent: bool,
}

impl DownloadGuard {
    fn new(tx: Sender<Msg>) -> Self {
        Self { tx, sent: false }
    }

    fn finish(&mut self, result: Result<Vec<PathBuf>, String>) {
        let _ = self.tx.send(Msg::DownloadDone(result));
        self.sent = true;
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.tx.send(Msg::DownloadDone(Err(
                "download thread panicked before reporting a result".to_string(),
            )));
        }
    }
}

/// Same safety net for the runtime download thread.
struct RuntimeGuard {
    tx: Sender<Msg>,
    sent: bool,
}

impl RuntimeGuard {
    fn new(tx: Sender<Msg>) -> Self {
        Self { tx, sent: false }
    }

    fn finish(&mut self, result: Result<RuntimeInstall, String>) {
        let _ = self.tx.send(Msg::RuntimeDone(result));
        self.sent = true;
    }
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.tx.send(Msg::RuntimeDone(Err(
                "runtime download thread panicked before reporting a result".to_string(),
            )));
        }
    }
}

/// Safety net for the background preload thread: a panic must clear the
/// `preloading` flag instead of leaving Recognize disabled forever.
struct PreloadGuard {
    tx: Sender<Msg>,
    sent: bool,
}

impl PreloadGuard {
    fn new(tx: Sender<Msg>) -> Self {
        Self { tx, sent: false }
    }

    fn finish(&mut self, result: Result<Arc<OcrServer>, String>) {
        let _ = self.tx.send(Msg::PreloadDone(result));
        self.sent = true;
    }
}

impl Drop for PreloadGuard {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.tx.send(Msg::PreloadDone(Err(
                "preload thread panicked before reporting a result".to_string(),
            )));
        }
    }
}

/// What the user can do after an error. Kept separate from the message so the
/// error card can offer the right button instead of a generic "try again".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FailureKind {
    Model,
    Runtime,
    Pdfium,
    File,
    Output,
    Password,
    Pages,
    Timeout,
    #[default]
    Unknown,
}

/// What the bottom status bar should say, derived from the app state instead of
/// a stale sentence left over from the previous action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusPhase {
    Empty,
    Idle(usize),
    Running,
    /// A download failure/cancellation notice that must survive until the next
    /// action (the detailed cause is in the setup card and log).
    Notice,
    Result {
        files: usize,
        pages: usize,
        cancelled: bool,
    },
    Error,
}

struct OcrApp {
    inputs: Vec<JobInput>,
    output_dir: String,
    format: OutputFormat,
    extract_blocks: BlockExtraction,
    device: Device,
    dpi: u32,
    /// Page orientation applied before OCR (Auto by default).
    rotation: Rotation,
    pages: String,
    password: String,
    /// Default recursion for newly added folders (the Advanced checkbox).
    /// Existing items keep their own `JobInput.recursive` flag.
    recursive: bool,
    model_dir: String,
    llama_dir: String,
    pdfium: String,
    runtime_dir: String,
    max_pixels: u64,
    max_tokens: u32,
    /// Fast/quality profile: 2048 or 4096 vision tokens per image.
    image_max_tokens: u32,
    /// PDF pages recognized at the same time (1 or 2).
    parallel_pages: u32,
    /// Detail-pass master switch (off disables the extra OCR requests).
    detail_pass: DetailPass,
    /// Whether a high/medium fused table may replace the recognized one.
    detail_apply_table: bool,
    /// Whether unambiguous header fields may be replaced in Text blocks.
    detail_apply_header: bool,
    quality_checks: bool,
    quality_report: QualityReportMode,
    quality_completeness: bool,
    quality_coverage_pass: bool,
    quality_coverage_image: bool,
    /// Advanced: DPI multipliers as a comma-separated string (`2,3`).
    detail_scales: String,
    detail_max_requests: u32,
    /// CPU detail-pass permission (`false` keeps the default skip).
    detail_on_cpu_allowed: bool,
    /// Keep llama-server loaded between jobs (preferences toggle, default on).
    preload_model: bool,
    timeout_secs: u64,
    /// Interface language: environment override, saved choice or OS locale.
    lang: Lang,

    running: bool,
    cancelling: bool,
    cancel: Arc<AtomicBool>,
    rx: Option<Receiver<Msg>>,
    progress: f32,
    job_progress: f32,
    /// A paste release was seen in `raw_input_hook`; consumed by `update`.
    paste_requested: bool,
    /// A plain V press reached egui and has not been released yet. Used to tell
    /// a normal V keypress from the release of a Ctrl+V press that egui-winit
    /// swallowed.
    v_key_down: bool,
    /// A plain Insert press reached egui and has not been released yet.
    insert_down: bool,
    /// Shift state captured when Insert went down: Shift+Insert may release
    /// Shift before Insert, so the release modifier cannot be trusted alone.
    insert_shift: bool,
    /// Set by egui-winit's Ctrl+Insert translation into `Event::Copy`/`Cut`.
    /// The following Insert release is suppressed until this deadline, and
    /// unconditionally while the release still carries Ctrl (a long hold
    /// outlives the deadline); C/X releases, any delivered key press and focus
    /// loss clear it earlier. The deadline keeps a Copy/Cut without a C/X
    /// release (context menu, programmatic copy, lost keyup) from swallowing a
    /// later Shift+Insert.
    suppress_insert_until: Option<Instant>,
    /// PNGs written by clipboard pastes in this session; removed on `Drop`.
    pasted: Vec<PathBuf>,
    /// Folder for pasted PNGs: this instance's private session in the real GUI.
    clipboard_dir: PathBuf,
    /// Lock held for the process lifetime; `None` in tests and when the
    /// private session could not be created.
    clipboard_lock: Option<File>,
    /// Private session folder, removed by `Drop` when the worker is done.
    clipboard_session: Option<PathBuf>,
    /// False when startup could not create a safe private session; pasting is
    /// refused rather than writing through a symlinked path.
    clipboard_ready: bool,
    status: String,
    logs: Vec<LogLine>,
    last_report: Option<JobReport>,
    last_error: Option<String>,
    last_error_kind: FailureKind,
    download_notice: bool,
    /// Language whose window title was already sent to the viewport.
    last_title_lang: Option<Lang>,

    /// A sidecar kept alive between jobs. `None` means the next job starts its
    /// own engine (CLI behaviour and the fallback after a preload failure).
    preloaded: Option<Arc<OcrServer>>,
    preloading: bool,
    /// Configuration the current `preloaded`/`preloading` state belongs to.
    preload_key: Option<String>,
    preload_rx: Option<Receiver<Msg>>,
    preload_error: Option<String>,
    preload_cancel: Option<Arc<AtomicBool>>,
    /// Demo/screenshot runs must never download the model into VRAM.
    demo_run: bool,

    job_started: Option<Instant>,
    job_files_total: usize,
    job_file_index: usize,
    current_file: Option<String>,
    page: u32,
    page_total: u32,
    page_selected_index: u32,
    page_selected_total: u32,
    pages_done: u32,
    page_seconds_total: f64,
    /// Speed settings of the running job (settings can change between jobs).
    job_image_max_tokens: u32,
    job_parallel_pages: u32,

    model_status: ModelStatus,
    runtime: RuntimeStatus,
    setup_key: (String, String, String, String),

    downloading: bool,
    runtime_downloading: bool,
    download_cancel: Arc<AtomicBool>,
    runtime_cancel: Arc<AtomicBool>,
    download_text: String,
    runtime_text: String,
    download_last_percent: Option<u32>,
    runtime_last_percent: Option<u32>,
    download_file_index: usize,
    download_file_total: usize,
    download_started: Option<Instant>,
    runtime_started: Option<Instant>,
    runtime_component: Option<RuntimeComponent>,
    confirm_replace: bool,
    confirm_runtime_replace: bool,

    show_help: bool,
    show_advanced: bool,
    show_password: bool,
    show_details: bool,
    scroll_log: bool,
    fonts_installed: bool,
    forced_theme: Option<egui::Theme>,
    shot: Option<demo::Shot>,
    started_at: Instant,
}

impl OcrApp {
    /// Install the embedded fonts before the first egui pass: `set_fonts` only
    /// becomes active at the start of the next pass, so doing it inside `draw`
    /// would panic on the first pixel label.
    fn new_with_context(cc: &eframe::CreationContext<'_>) -> Self {
        ui::install_fonts(&cc.egui_ctx);
        ui::apply_style(&cc.egui_ctx);
        let mut app = Self::new();
        app.fonts_installed = true;
        // The real GUI creates its own private clipboard session at startup.
        // `start_session` also cleans stale sessions, but only after it has
        // checked the cache root and the clipboard root for symlinks; cleanup
        // must never run before those checks. Pasting must never clean up: a
        // pasted file can still be in `inputs` for the whole session. This is
        // not in `new()` so tests never touch the real cache folder.
        let base = clipboard::base_dir();
        match clipboard::start_session() {
            Ok(session) => {
                app.clipboard_dir = session.dir.clone();
                app.clipboard_session = Some(session.dir);
                app.clipboard_lock = Some(session.lock);
                app.clipboard_ready = true;
            }
            Err(error) => {
                // Never write through an unsafe path: disable paste for this
                // process and keep the GUI usable.
                app.clipboard_dir = base;
                app.clipboard_ready = false;
                app.log(
                    format!("warning: clipboard paste is disabled: {error:#}"),
                    true,
                );
            }
        }
        app
    }

    fn new() -> Self {
        let prefs = prefs::load();
        // Priority: explicit environment override, the remembered choice, then
        // the operating-system locale.
        let lang = lang_from_prefs(&prefs);
        let demo = demo::Demo::from_env();
        let run_demo = demo.run;
        let demo_state = demo.state.clone();
        let output = demo
            .output_dir
            .clone()
            .or_else(|| prefs.output_dir().map(PathBuf::from))
            .unwrap_or_else(prefs::default_output_dir);
        let format = prefs
            .format
            .as_deref()
            .and_then(|value| OutputFormat::from_str(value).ok())
            .unwrap_or(OutputFormat::Both);
        let extract_blocks = prefs.extract_blocks();
        let device = demo
            .device
            .or_else(|| {
                prefs
                    .device
                    .as_deref()
                    .and_then(|value| Device::from_str(value).ok())
            })
            .unwrap_or(Device::Auto);
        let dpi = prefs.dpi.unwrap_or(192).clamp(72, 600);
        let rotation = prefs.rotation();
        let image_max_tokens = prefs.image_max_tokens(DEFAULT_IMAGE_MAX_TOKENS);
        let parallel_pages = prefs.parallel_pages();
        let quality = prefs.quality_settings();
        let detail_pass = quality.detail_pass;
        let detail_apply_table = quality.detail_apply.applies_table();
        let detail_apply_header = quality.detail_apply.applies_header();
        let quality_checks = quality.quality_checks;
        let quality_report = quality.quality_report;
        let quality_completeness = quality.completeness;
        let quality_coverage_pass = quality.coverage_pass.enabled();
        let quality_coverage_image = quality.coverage_image;
        let detail_scales = quality
            .detail_scales
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let detail_max_requests = quality.detail_max_requests;
        let detail_on_cpu_allowed = quality.detail_on_cpu == DetailOnCpu::Allow;
        let preload_model = prefs.preload_model;
        // The screenshot harness and simulated states must stay cheap: no
        // sidecar, no model load, no VRAM use while taking a picture.
        let demo_run = demo.run || demo.shot.is_some() || demo.state.is_some();
        // Tool paths are restored verbatim, even when they no longer exist: the
        // setup panel then shows "missing" and the user can fix the field
        // instead of silently falling back to auto-discovery.
        let model_dir = prefs.model_dir.clone();
        let runtime_dir = prefs.runtime_dir.clone();
        let llama_dir = prefs.llama_dir.clone();
        let pdfium = prefs.pdfium.clone();
        let pages = demo.pages.clone().unwrap_or_else(|| prefs.pages.clone());
        let max_pixels = prefs.max_pixels_or(DEFAULT_MAX_PIXELS);
        let max_tokens = prefs.max_tokens_or(DEFAULT_MAX_TOKENS);
        let timeout_secs = prefs.timeout_secs_or(600);

        let mut app = Self {
            inputs: demo
                .inputs
                .into_iter()
                .map(|path| {
                    let recursive = prefs.recursive && path.is_dir();
                    JobInput::new(path, recursive)
                })
                .collect(),
            output_dir: output.display().to_string(),
            format,
            extract_blocks,
            device,
            dpi,
            rotation,
            pages,
            password: String::new(),
            recursive: prefs.recursive,
            model_dir,
            llama_dir,
            pdfium,
            runtime_dir,
            max_pixels,
            max_tokens,
            image_max_tokens,
            parallel_pages,
            detail_pass,
            detail_apply_table,
            detail_apply_header,
            quality_checks,
            quality_report,
            quality_completeness,
            quality_coverage_pass,
            quality_coverage_image,
            detail_scales,
            detail_max_requests,
            detail_on_cpu_allowed,
            preload_model,
            timeout_secs,
            lang,

            running: false,
            cancelling: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            progress: 0.0,
            job_progress: 0.0,
            paste_requested: false,
            v_key_down: false,
            insert_down: false,
            insert_shift: false,
            suppress_insert_until: None,
            pasted: Vec::new(),
            clipboard_dir: clipboard::base_dir(),
            clipboard_lock: None,
            clipboard_session: None,
            clipboard_ready: false,
            status: tr(lang, "Добавьте файлы — начнём с шага 1.").to_string(),
            logs: Vec::new(),
            last_report: None,
            last_error: None,
            last_error_kind: FailureKind::Unknown,
            download_notice: false,
            last_title_lang: None,

            preloaded: None,
            preloading: false,
            preload_key: None,
            preload_rx: None,
            preload_error: None,
            preload_cancel: None,
            demo_run,

            job_started: None,
            job_files_total: 0,
            job_file_index: 0,
            current_file: None,
            page: 0,
            page_total: 0,
            page_selected_index: 0,
            page_selected_total: 0,
            pages_done: 0,
            page_seconds_total: 0.0,
            job_image_max_tokens: DEFAULT_IMAGE_MAX_TOKENS,
            job_parallel_pages: 1,

            model_status: ModelStatus::Missing {
                dir: PathBuf::new(),
                reason: String::new(),
            },
            runtime: RuntimeStatus {
                pdfium: Err(String::new()),
                pdfium_source: PdfiumSource::Auto,
                llama: Vec::new(),
                llama_searched: Vec::new(),
                llama_warnings: Vec::new(),
            },
            setup_key: (String::new(), String::new(), String::new(), String::new()),

            downloading: false,
            runtime_downloading: false,
            download_cancel: Arc::new(AtomicBool::new(false)),
            runtime_cancel: Arc::new(AtomicBool::new(false)),
            download_text: String::new(),
            runtime_text: String::new(),
            download_last_percent: None,
            runtime_last_percent: None,
            download_file_index: 0,
            download_file_total: 0,
            download_started: None,
            runtime_started: None,
            runtime_component: None,
            confirm_replace: false,
            confirm_runtime_replace: false,

            show_help: demo.show_help,
            show_advanced: demo.advanced,
            show_password: false,
            show_details: false,
            scroll_log: false,
            fonts_installed: false,
            forced_theme: demo.theme,
            shot: demo.shot,
            started_at: Instant::now(),
        };
        app.refresh_setup();
        app.maybe_start_preload();
        app.apply_demo_state(demo_state.as_deref());
        // Screenshot harness only: pre-fill state and optionally press the main
        // button once. The flags are inert when the variables are absent.
        if run_demo && app.can_start() {
            app.start();
        }
        app
    }

    /// Switch the interface language.
    ///
    /// Language-independent state is kept; only the transient error/status
    /// text is cleared, because it belongs to the previous language. A later
    /// UI pass fills the neutral status line and persists the choice.
    pub(crate) fn set_language(&mut self, lang: Lang) {
        if self.lang == lang {
            return;
        }
        self.lang = lang;
        self.last_error = None;
        self.last_error_kind = FailureKind::Unknown;
        self.status.clear();
    }

    /// Screenshot-only visual states. These do not start a job thread, open a
    /// socket or touch a document; they only populate the fields the result
    /// window reads.
    fn apply_demo_state(&mut self, state: Option<&str>) {
        match state {
            Some("done") => {
                let output = self.output_dir.clone();
                let files = self.inputs.len().max(1);
                self.last_report = Some(JobReport {
                    output_dir: output.clone(),
                    documents_ok: files,
                    documents_failed: 0,
                    pages_ok: 12,
                    pages_failed: 0,
                    cancelled: false,
                    elapsed_ms: 185_000,
                    device: "gpu".to_string(),
                    model: "local".to_string(),
                    llama_server: "llama-server".to_string(),
                    outputs: vec![
                        format!("{output}/invoice.md"),
                        format!("{output}/invoice.html"),
                        format!("{output}/invoice.json"),
                    ],
                    documents: Vec::new(),
                });
                self.status = result_text(self.lang, files, 12);
            }
            Some("running") => {
                self.running = true;
                self.job_started = Some(Instant::now());
                self.job_files_total = self.inputs.len().max(1);
                self.job_file_index = 1;
                self.current_file = self
                    .inputs
                    .first()
                    .and_then(|input| input.path.file_name())
                    .map(|name| name.to_string_lossy().into_owned());
                self.page = 2;
                self.page_total = 5;
                self.page_selected_index = 2;
                self.page_selected_total = 5;
                self.pages_done = 1;
                self.page_seconds_total = 18.0;
                self.job_progress = 0.4;
                self.status = fill(trf(self.lang, "Страница {} из {}: распознаём…"), &[&2, &5]);
            }
            Some("error") => {
                self.last_error = Some(
                    tr(
                        self.lang,
                        "Не удалось прочитать файл. Он не изменён. Выберите другой файл.",
                    )
                    .to_string(),
                );
                self.last_error_kind = FailureKind::File;
                self.status = self.last_error.clone().unwrap_or_default();
            }
            _ => {}
        }
    }

    fn log(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        // The window log is not available before a crash; mirror everything
        // (especially preflight/download errors) into the file log.
        gui_log::write(&text);
        self.logs.push(LogLine { text, error });
        if self.logs.len() > 2000 {
            self.logs.drain(..200);
        }
    }

    fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            if !self.inputs.iter().any(|input| input.path == path) {
                let recursive = self.recursive && path.is_dir();
                self.inputs.push(JobInput::new(path, recursive));
            }
        }
        self.last_error = None;
    }

    fn path_key(&self) -> (String, String, String, String) {
        (
            self.model_dir.trim().to_string(),
            self.llama_dir.trim().to_string(),
            self.pdfium.trim().to_string(),
            self.runtime_dir.trim().to_string(),
        )
    }

    /// Re-run the cheap setup checks: model files/sizes and the external
    /// runtime. Called at startup, after a path changes and after a download.
    fn refresh_setup(&mut self) {
        let model_dir = self.resolved_model_dir();
        self.model_status = model_status(&model_dir);
        let llama = self.resolved_llama_dir();
        let pdfium = self.resolved_pdfium();
        self.runtime = runtime_status(llama.as_deref(), pdfium.as_deref());
        self.setup_key = self.path_key();
    }

    fn maybe_refresh_setup(&mut self) {
        if self.path_key() != self.setup_key {
            self.refresh_setup();
        }
    }

    /// Preload is a convenience, never part of tests or the screenshot harness.
    fn preload_allowed(&self) -> bool {
        !self.demo_run && !cfg!(test) && std::env::var_os("OCR_GUI_NO_PRELOAD").is_none()
    }

    /// Configuration fingerprint of the sidecar. A preloaded server is reused
    /// only for an identical model/runtime/device/quality/parallel setup.
    fn preload_key(&self) -> Option<String> {
        if !self.setup_complete() {
            return None;
        }
        let model_dir = self.resolved_model_dir();
        let llama_dir = non_empty_path(&self.llama_dir);
        Some(format!(
            "model={}|llama={}|runtime={}|pdfium={}|device={}|image_tokens={}|parallel={}|timeout={}",
            model_dir.display(),
            llama_dir
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            self.runtime_dir.trim(),
            self.pdfium.trim(),
            self.device.as_str(),
            self.image_max_tokens,
            self.parallel_pages.clamp(1, 2),
            self.timeout_secs,
        ))
    }

    /// `EngineConfig` matching the next job exactly: same model/llama paths,
    /// device, image-token budget and page parallelism.
    fn preload_engine_config(&self) -> EngineConfig {
        let mut config = EngineConfig::new(self.resolved_model_dir());
        config.llama_dir = non_empty_path(&self.llama_dir);
        config.device = self.device;
        config.max_tokens = self.max_tokens;
        config.image_max_tokens = self.image_max_tokens;
        config.parallel_pages = self.parallel_pages.clamp(1, 2);
        config.request_timeout = Duration::from_secs(self.timeout_secs.max(1));
        // Keep the `-c` value consistent with a regular job for `-np 2`.
        config.context_size = server_tuning(&config).context_size;
        config
    }

    /// Drop the current server reference and cancel an in-flight startup. The
    /// process itself is killed on the last `Arc`/`Drop`; a running job that
    /// already cloned the handle keeps it alive until that job ends.
    fn stop_preload_state(&mut self) {
        if let Some(cancel) = self.preload_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        self.preload_rx = None;
        self.preloading = false;
        self.preloaded = None;
        self.preload_key = None;
        self.preload_error = None;
    }

    /// Start, keep or stop the background sidecar according to the toggle and
    /// the current setup. Called at startup, after setup changes (the key is
    /// compared every frame) and from the device/quality/parallel controls.
    fn maybe_start_preload(&mut self) {
        if !self.preload_allowed() {
            if self.preloaded.is_some() || self.preloading || self.preload_key.is_some() {
                self.stop_preload_state();
            }
            return;
        }
        if !self.preload_model {
            if self.preloaded.is_some() || self.preloading || self.preload_key.is_some() {
                self.stop_preload_state();
                self.log("preload: disabled; releasing the model", false);
                if !self.running {
                    self.status = tr(self.lang, "Предзагрузка выключена.").to_string();
                }
            }
            return;
        }

        // A dead server must not silence the "model in memory" status. Keep
        // the key so a repeatedly crashing sidecar is not respawned every frame;
        // the next job (or a settings change) starts a fresh engine.
        if let Some(server) = &self.preloaded {
            if !server.is_alive() {
                self.preloaded = None;
                self.preload_error =
                    Some(tr(self.lang, "Движок предзагрузки остановился.").to_string());
                self.log(
                    "warning: preloaded engine is no longer running; the next job will start its own",
                    true,
                );
            }
        }

        let Some(key) = self.preload_key() else {
            if self.preloaded.is_some() || self.preloading || self.preload_key.is_some() {
                self.stop_preload_state();
            }
            return;
        };

        if self.preload_key.as_deref() == Some(key.as_str()) {
            return;
        }
        // Settings changed while a job is using the old engine: restart after
        // the job finishes instead of loading a second model into memory.
        if self.running {
            return;
        }

        self.stop_preload_state();
        self.preload_key = Some(key);
        self.preload_error = None;
        let config = self.preload_engine_config();
        let cancel = Arc::new(AtomicBool::new(false));
        self.preload_cancel = Some(cancel.clone());
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.preload_rx = Some(rx);
        self.preloading = true;
        if !self.running {
            self.status = tr(self.lang, "Загружаем модель в память…").to_string();
        }
        self.log(
            format!(
                "preload: starting llama-server for {} ({})",
                self.resolved_model_dir().display(),
                self.device.as_str()
            ),
            false,
        );
        std::thread::spawn(move || {
            let mut guard = PreloadGuard::new(tx);
            let mut log = |message: &str| {
                gui_log::write(format!("preload: {message}"));
            };
            let result = OcrServer::start(&config, &cancel, &mut log)
                .map(Arc::new)
                .map_err(|error| format!("{error:#}"));
            guard.finish(result);
        });
    }

    /// Drain background preload results. Kept separate from `poll` because the
    /// preload channel must stay open while jobs/downloads use `self.rx`.
    fn poll_preload(&mut self) {
        loop {
            let received = match self.preload_rx.as_ref() {
                Some(rx) => rx.try_recv(),
                None => return,
            };
            let message = match received {
                Ok(message) => message,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.preloading = false;
                    self.preload_rx = None;
                    if self.preload_error.is_none() {
                        self.preload_error = Some(
                            tr(self.lang, "Поток предзагрузки завершился без результата.")
                                .to_string(),
                        );
                        self.log(
                            "warning: preload thread exited without reporting a result",
                            true,
                        );
                    }
                    break;
                }
            };
            match message {
                Msg::PreloadDone(Ok(server)) => {
                    self.preloading = false;
                    self.preload_rx = None;
                    self.preload_error = None;
                    self.preloaded = Some(server);
                    let text = tr(
                        self.lang,
                        "Модель в памяти — первый документ начнётся быстрее.",
                    );
                    self.log(text, false);
                    if !self.running {
                        self.status = text.to_string();
                    }
                }
                Msg::PreloadDone(Err(error)) => {
                    self.preloading = false;
                    self.preload_rx = None;
                    self.preload_error = Some(error.clone());
                    self.log(format!("warning: cannot preload model: {error}"), true);
                    if !self.running {
                        self.status = tr(
                            self.lang,
                            "Предзагрузка не удалась — распознавание запустит движок само.",
                        )
                        .to_string();
                    }
                }
                _ => {
                    // The preload channel only carries PreloadDone.
                    self.log(
                        "warning: unexpected background message on the preload channel",
                        true,
                    );
                }
            }
        }
    }

    fn resolved_model_dir(&self) -> PathBuf {
        let explicit = non_empty_path(&self.model_dir);
        let env = std::env::var_os(MODEL_ENV);
        resolve_model_dir(explicit.as_deref(), env.as_deref())
    }

    /// Folder the next Download runtime goes to: the edited field or the
    /// platform app-data folder. Never a hidden path.
    fn target_runtime_dir(&self) -> PathBuf {
        non_empty_path(&self.runtime_dir).unwrap_or_else(default_runtime_dir)
    }

    /// The runtime folder participates in discovery even before the explicit
    /// llama dir / PDFium fields are filled (the user may have typed it).
    fn resolved_llama_dir(&self) -> Option<PathBuf> {
        non_empty_path(&self.llama_dir).or_else(|| non_empty_path(&self.runtime_dir))
    }

    fn resolved_pdfium(&self) -> Option<PathBuf> {
        non_empty_path(&self.pdfium).or_else(|| non_empty_path(&self.runtime_dir))
    }

    fn setup_complete(&self) -> bool {
        // PDFium is part of the setup: a runtime with llama-server but no
        // PDFium still fails on every PDF, so keep the paths (and the PDFium
        // panel) visible instead of collapsing Advanced.
        self.model_status.is_ready() && self.runtime.is_ready()
    }

    /// A setup error card disappears as soon as the missing piece is found, so
    /// the user is not left with a stale "not found" next to a ready chip.
    fn clear_setup_error_if_fixed(&mut self) {
        let fixed = match self.last_error_kind {
            FailureKind::Model => self.model_status.is_ready(),
            FailureKind::Runtime | FailureKind::Pdfium => self.runtime.is_ready(),
            _ => false,
        };
        if fixed {
            self.last_error = None;
            self.last_error_kind = FailureKind::Unknown;
            self.download_notice = false;
        }
    }

    /// Why the main button cannot be pressed right now. `None` means ready.
    fn start_blocker(&self) -> Option<&'static str> {
        if self.running {
            Some(tr(self.lang, "Распознавание уже идёт."))
        } else if self.downloading || self.runtime_downloading {
            Some(tr(self.lang, "Дождитесь окончания загрузки."))
        } else if self.inputs.is_empty() {
            Some(tr(self.lang, "Сначала добавьте файлы."))
        } else if !self.setup_complete() {
            Some(tr(
                self.lang,
                "Сначала подготовьте инструменты в карточке выше.",
            ))
        } else if self.output_dir.trim().is_empty() {
            Some(tr(self.lang, "Выберите папку для сохранения."))
        } else if self.preloading && self.preload_error.is_none() {
            Some(tr(self.lang, "Модель загружается в память…"))
        } else {
            None
        }
    }

    fn can_start(&self) -> bool {
        self.start_blocker().is_none()
    }

    /// Derive the status-bar phase from high-level state. The stored `status`
    /// is only used as the detail for running/error/notice phases; an idle list
    /// always gets the actionable file hint instead of a leftover sentence.
    fn status_phase(&self) -> StatusPhase {
        if self.running || self.downloading || self.runtime_downloading || self.preloading {
            StatusPhase::Running
        } else if self.last_error.is_some() {
            StatusPhase::Error
        } else if self.download_notice {
            StatusPhase::Notice
        } else if let Some(report) = &self.last_report {
            StatusPhase::Result {
                files: report.documents_ok,
                pages: report.pages_ok,
                cancelled: report.cancelled,
            }
        } else if self.inputs.is_empty() {
            StatusPhase::Empty
        } else {
            StatusPhase::Idle(self.inputs.len())
        }
    }

    pub(crate) fn is_cpu_mode(&self) -> bool {
        match self.device {
            Device::Cpu => true,
            Device::Gpu => false,
            Device::Auto => !self
                .runtime
                .llama
                .iter()
                .any(|candidate| candidate.device == Device::Gpu),
        }
    }

    /// Resolve the GUI quality section into the shared job settings. Invalid
    /// advanced scales fall back to `2,3` instead of blocking recognition.
    fn quality_settings(&self) -> QualitySettings {
        let detail_apply = match (self.detail_apply_table, self.detail_apply_header) {
            (true, true) => DetailApply::All,
            (true, false) => DetailApply::Table,
            (false, true) => DetailApply::Header,
            (false, false) => DetailApply::Report,
        };
        QualitySettings {
            detail_pass: self.detail_pass,
            detail_scales: parse_detail_scales(&self.detail_scales).unwrap_or_else(|_| vec![2, 3]),
            detail_max_requests: self.detail_max_requests.min(64),
            detail_apply,
            quality_checks: self.quality_checks,
            quality_report: self.quality_report,
            completeness: self.quality_completeness,
            coverage_pass: if self.quality_coverage_pass {
                ocr_core::CoveragePass::Auto
            } else {
                ocr_core::CoveragePass::Off
            },
            coverage_image: self.quality_coverage_image,
            fail_on_quality: ocr_core::FailOnQuality::Off,
            detail_on_cpu: if self.detail_on_cpu_allowed {
                DetailOnCpu::Allow
            } else {
                DetailOnCpu::Skip
            },
        }
    }

    fn start(&mut self) {
        if self.running || self.downloading || self.runtime_downloading || self.inputs.is_empty() {
            return;
        }
        self.maybe_refresh_setup();
        if let Some(blocker) = self.start_blocker() {
            self.status = blocker.to_string();
            return;
        }
        let output_dir = PathBuf::from(self.output_dir.trim());
        if output_dir.as_os_str().is_empty() {
            self.status = tr(self.lang, "Выберите папку для сохранения.").to_string();
            return;
        }

        let options = JobOptions {
            inputs: self.inputs.clone(),
            output_dir,
            format: self.format,
            device: self.device,
            dpi: self.dpi,
            pages: if self.pages.trim().is_empty() {
                None
            } else {
                Some(self.pages.trim().to_string())
            },
            password: if self.password.trim().is_empty() {
                None
            } else {
                Some(self.password.trim().to_string())
            },
            model_dir: non_empty_path(&self.model_dir),
            llama_dir: non_empty_path(&self.llama_dir),
            pdfium: non_empty_path(&self.pdfium),
            max_pixels: self.max_pixels,
            max_tokens: self.max_tokens,
            rotation: self.rotation,
            image_max_tokens: self.image_max_tokens,
            parallel_pages: self.parallel_pages,
            request_timeout_secs: self.timeout_secs,
            extract_blocks: self.extract_blocks,
            quality: self.quality_settings(),
            preloaded_server: self.preloaded.clone(),
        };

        self.running = true;
        self.cancelling = false;
        self.progress = 0.0;
        self.job_progress = 0.0;
        self.last_report = None;
        self.last_error = None;
        self.last_error_kind = FailureKind::Unknown;
        self.download_notice = false;
        self.logs.clear();
        self.status = tr(self.lang, "Готовим документы…").to_string();
        self.job_started = Some(Instant::now());
        self.job_files_total = self.inputs.len();
        self.job_file_index = 0;
        self.current_file = None;
        self.page = 0;
        self.page_total = 0;
        self.page_selected_index = 0;
        self.page_selected_total = 0;
        self.pages_done = 0;
        self.page_seconds_total = 0.0;
        self.job_image_max_tokens = self.image_max_tokens;
        self.job_parallel_pages = self.parallel_pages.clamp(1, 2);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();

        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let mut guard = DoneGuard::new(tx.clone());
            let mut emit = |event: ProgressEvent| {
                let _ = tx.send(Msg::Event(event));
            };
            let result =
                run_job(&options, &cancel, &mut emit).map_err(|error| format!("{error:#}"));
            guard.finish(result);
        });
    }

    /// Download the pinned model files into the resolved model directory. The
    /// existing valid files (including renamed pairs such as `chandra-q4.gguf`)
    /// are recognised by the downloader and skipped.
    fn start_download(&mut self) {
        self.start_download_with_force(false);
    }

    /// Replace the model files: the downloader deletes the canonical files and
    /// their `.part` remainders, then fetches the pinned pair again. Used by
    /// the “Replace / Re-download” button after its explicit confirmation.
    fn start_download_force(&mut self) {
        self.start_download_with_force(true);
    }

    fn start_download_with_force(&mut self, force: bool) {
        if self.downloading || self.runtime_downloading || self.running {
            return;
        }
        self.maybe_refresh_setup();
        let dir = self.resolved_model_dir();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.status = tr(
                self.lang,
                "Не могу создать папку для модели. Проверьте права доступа.",
            )
            .to_string();
            self.log(
                format!("error: cannot create {}: {error}", dir.display()),
                true,
            );
            return;
        }
        self.downloading = true;
        self.confirm_replace = false;
        self.progress = 0.0;
        self.download_text = tr(self.lang, "Готовим загрузку…").to_string();
        self.download_last_percent = None;
        self.download_file_index = 0;
        self.download_file_total = 0;
        self.download_started = None;
        self.last_error = None;
        self.download_notice = false;
        self.status = tr(self.lang, "Скачиваем модель…").to_string();
        self.log(
            format!(
                "download{}: {REPO_URL} -> {}",
                if force { " (replace)" } else { "" },
                dir.display()
            ),
            false,
        );
        let cancel = Arc::new(AtomicBool::new(false));
        self.download_cancel = cancel.clone();

        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let mut guard = DownloadGuard::new(tx.clone());
            let mut emit = |event: DownloadProgress| {
                let _ = tx.send(Msg::Download(event));
            };
            let result = download_models_cancellable(&dir, force, &cancel, &mut emit)
                .map_err(|error| format!("{error:#}"));
            guard.finish(result);
        });
    }

    fn apply_runtime_dir(&mut self, folder: PathBuf) {
        self.runtime_dir = folder.display().to_string();
        self.llama_dir = folder.display().to_string();
        self.pdfium = pdfium_for_runtime(&folder)
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.refresh_setup();
        self.clear_setup_error_if_fixed();
        if self.runtime.is_ready() {
            self.download_notice = false;
        }
        let status = runtime_message(self.lang, &self.runtime);
        self.log(
            format!("runtime folder: {} — {status}", folder.display()),
            !self.runtime.is_ready(),
        );
        self.status = status;
        self.save_prefs();
    }

    /// Called when the Runtime folder text field changes. The folder drives
    /// both llama-server discovery and the PDFium lookup until the user
    /// overrides them with the advanced fields.
    fn apply_runtime_dir_text(&mut self) {
        let trimmed = self.runtime_dir.trim().to_string();
        if trimmed.is_empty() {
            self.llama_dir.clear();
            self.pdfium.clear();
        } else {
            let folder = PathBuf::from(&trimmed);
            self.llama_dir = trimmed;
            self.pdfium = pdfium_for_runtime(&folder)
                .map(|path| path.display().to_string())
                .unwrap_or_default();
        }
        self.refresh_setup();
        self.clear_setup_error_if_fixed();
        if self.runtime.is_ready() {
            self.download_notice = false;
        }
        self.save_prefs();
    }

    /// Download llama-vulkan + llama-cpu + PDFium into the runtime folder.
    /// The model download and the runtime download are independent and never
    /// run at the same time.
    fn start_runtime_download(&mut self, force: bool) {
        if self.downloading || self.runtime_downloading || self.running {
            return;
        }
        self.maybe_refresh_setup();
        let dir = self.target_runtime_dir();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            self.status = tr(
                self.lang,
                "Не могу создать папку для движка. Проверьте права доступа.",
            )
            .to_string();
            self.log(
                format!("error: cannot create {}: {error}", dir.display()),
                true,
            );
            return;
        }
        self.runtime_downloading = true;
        self.confirm_runtime_replace = false;
        self.progress = 0.0;
        self.runtime_text = tr(self.lang, "Готовим загрузку…").to_string();
        self.runtime_last_percent = None;
        self.runtime_started = None;
        self.runtime_component = None;
        self.last_error = None;
        self.download_notice = false;
        self.status = tr(self.lang, "Скачиваем движок…").to_string();
        self.log(
            format!(
                "runtime download{}: llama.cpp b12535 + pdfium 8165 -> {}",
                if force { " (replace)" } else { "" },
                dir.display()
            ),
            false,
        );
        let cancel = Arc::new(AtomicBool::new(false));
        self.runtime_cancel = cancel.clone();

        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = std::sync::mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let mut guard = RuntimeGuard::new(tx.clone());
            let mut emit = |progress: RuntimeProgress| {
                let _ = tx.send(Msg::Runtime(progress));
            };
            let result = download_runtime(&dir, force, &cancel, &mut emit)
                .map_err(|error| format!("{error:#}"));
            guard.finish(result);
        });
    }

    fn poll(&mut self) {
        loop {
            let message = match &self.rx {
                Some(rx) => match rx.try_recv() {
                    Ok(message) => message,
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        // The worker vanished without a final message (panic
                        // before the guard existed, or a dropped sender): leave
                        // the busy state instead of spinning forever.
                        if self.running {
                            self.running = false;
                            self.cancelling = false;
                            self.last_error = Some(
                                tr(
                                    self.lang,
                                    "Работа неожиданно остановилась. Документы не изменены. \
                                     Подробности — в журнале.",
                                )
                                .to_string(),
                            );
                            self.last_error_kind = FailureKind::Unknown;
                            self.status = tr(
                                self.lang,
                                "Работа неожиданно остановилась. Подробности — в журнале.",
                            )
                            .to_string();
                            self.log(
                                "error: worker thread exited without reporting a result"
                                    .to_string(),
                                true,
                            );
                        }
                        if self.downloading {
                            self.downloading = false;
                            self.status = tr(
                                self.lang,
                                "Загрузка модели остановилась. Проверьте интернет и повторите.",
                            )
                            .to_string();
                            self.log(
                                "error: download thread exited without reporting a result"
                                    .to_string(),
                                true,
                            );
                        }
                        if self.runtime_downloading {
                            self.runtime_downloading = false;
                            self.status = tr(
                                self.lang,
                                "Загрузка движка остановилась. Проверьте интернет и повторите.",
                            )
                            .to_string();
                            self.log(
                                "error: runtime download thread exited without reporting a result"
                                    .to_string(),
                                true,
                            );
                        }
                        self.rx = None;
                        break;
                    }
                },
                None => return,
            };
            match message {
                Msg::Event(event) => self.handle_event(event),
                Msg::Done(result) => {
                    self.running = false;
                    self.cancelling = false;
                    self.job_progress = 1.0;
                    match result {
                        Ok(report) => {
                            let partial = report.documents_failed > 0 || report.pages_failed > 0;
                            self.status = if report.cancelled {
                                tr(self.lang, "Остановлено. Уже готовые страницы сохранены.")
                                    .to_string()
                            } else if partial {
                                fill(
                                    trf(
                                        self.lang,
                                        "Готово с замечаниями: {} сохранено, {} не удалось. \
                                         Подробности — в журнале.",
                                    ),
                                    &[
                                        &format_pages(self.lang, report.pages_ok),
                                        &format_pages(self.lang, report.pages_failed),
                                    ],
                                )
                            } else {
                                result_text(self.lang, report.documents_ok, report.pages_ok)
                            };
                            if partial {
                                let status = self.status.clone();
                                self.log(status, true);
                            }
                            self.last_error = None;
                            self.last_error_kind = FailureKind::Unknown;
                            self.download_notice = false;
                            self.last_report = Some(report);
                        }
                        Err(error) => {
                            // Keep the raw chain in the log only; the status bar
                            // names the cause and never shows `os error 3`.
                            self.last_error_kind = classify_failure(&error);
                            self.last_error = Some(friendly_failure(self.lang, &error));
                            self.status = self.last_error.clone().unwrap_or_default();
                            self.log(format!("error: {error}"), true);
                        }
                    }
                    self.rx = None;
                    return;
                }
                Msg::Download(progress) => self.handle_download_progress(progress),
                Msg::DownloadDone(result) => {
                    self.downloading = false;
                    self.download_started = None;
                    match result {
                        Ok(files) => {
                            self.progress = 1.0;
                            self.download_notice = false;
                            for file in &files {
                                let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
                                self.log(
                                    format!(
                                        "model file: {} ({})",
                                        file.display(),
                                        human_bytes(size)
                                    ),
                                    false,
                                );
                            }
                            self.refresh_setup();
                            self.status = if self.model_status.is_ready() {
                                tr(self.lang, "Модель готова. Можно продолжать.").to_string()
                            } else {
                                tr(
                                    self.lang,
                                    "Файлы модели неполные. Нажмите «Заменить…», чтобы скачать заново.",
                                )
                                .to_string()
                            };
                            let error = !self.model_status.is_ready();
                            self.log(self.status.clone(), error);
                        }
                        Err(error) => {
                            let cancelled = error.to_ascii_lowercase().contains("cancel");
                            self.status = download_failure_status(self.lang, &error, cancelled);
                            self.download_text = self.status.clone();
                            self.download_notice = true;
                            self.log(format!("error: {error}"), true);
                            if download_needs_replace(&error) {
                                self.log(
                                    "use the Replace / Re-download button to replace the existing model files",
                                    true,
                                );
                                self.confirm_replace = true;
                            }
                            self.refresh_setup();
                        }
                    }
                    self.rx = None;
                    return;
                }
                Msg::Runtime(progress) => self.handle_runtime_progress(progress),
                Msg::PreloadDone(_) => {
                    // Preload results arrive on the dedicated `preload_rx`
                    // channel (`poll_preload`), never on the job channel.
                }
                Msg::RuntimeDone(result) => {
                    self.runtime_downloading = false;
                    self.runtime_started = None;
                    self.runtime_component = None;
                    match result {
                        Ok(install) => {
                            self.progress = 1.0;
                            self.download_notice = false;
                            let target = install.dir.clone();
                            self.apply_runtime_dir(target.clone());
                            self.log(
                                format!("runtime gpu: {}", install.llama_gpu.display()),
                                false,
                            );
                            self.log(
                                format!("runtime cpu: {}", install.llama_cpu.display()),
                                false,
                            );
                            self.log(
                                format!("runtime pdfium: {}", install.pdfium.display()),
                                false,
                            );
                            self.status = if self.runtime.is_ready() {
                                tr(
                                    self.lang,
                                    "Движок и просмотр PDF готовы. Можно распознавать.",
                                )
                                .to_string()
                            } else {
                                runtime_message(self.lang, &self.runtime)
                            };
                            let error = !self.runtime.is_ready();
                            self.log(self.status.clone(), error);
                        }
                        Err(error) => {
                            let cancelled = error.to_ascii_lowercase().contains("cancel");
                            self.status = if cancelled {
                                tr(
                                    self.lang,
                                    "Загрузка движка остановлена. Часть файлов сохранена — при \
                                     следующей попытке продолжим.",
                                )
                                .to_string()
                            } else {
                                tr(
                                    self.lang,
                                    "Не удалось скачать движок. Проверьте подключение к интернету \
                                     и повторите.",
                                )
                                .to_string()
                            };
                            self.runtime_text = self.status.clone();
                            self.download_notice = true;
                            self.log(format!("error: {error}"), true);
                            self.refresh_setup();
                        }
                    }
                    self.rx = None;
                    return;
                }
            }
        }
    }

    fn handle_runtime_progress(&mut self, progress: RuntimeProgress) {
        if self.runtime_component != Some(progress.component) {
            self.runtime_component = Some(progress.component);
            self.runtime_started = Some(Instant::now());
        }
        let total = progress.total.max(1);
        let fraction = (progress.downloaded as f32 / total as f32).min(1.0);
        self.progress = fraction;
        let percent = (fraction * 100.0).round() as u32;
        let label = runtime_component_label(self.lang, progress.component);
        let suffix = if progress.skipped {
            format!(" • {}", tr(self.lang, "уже на месте"))
        } else {
            String::new()
        };
        self.runtime_text = format!(
            "{label} • {}{suffix}",
            ui::progress_text_lang(
                self.lang,
                progress.downloaded,
                progress.total,
                self.runtime_started,
            )
        );
        self.status = if progress.done {
            fill(trf(self.lang, "{}: готово."), &[&label])
        } else {
            tr(self.lang, "Скачиваем движок…").to_string()
        };
        let bucket = percent / 10;
        if progress.done
            || progress.skipped
            || self.runtime_last_percent.map(|last| last / 10) != Some(bucket)
        {
            self.runtime_last_percent = Some(percent);
            self.log(self.runtime_text.clone(), false);
        }
    }

    fn handle_download_progress(&mut self, progress: DownloadProgress) {
        if progress.file_index != self.download_file_index {
            self.download_file_index = progress.file_index;
            self.download_file_total = progress.file_count;
            // A new shard starts a new ETA window; otherwise the previous
            // 3 GB would distort the estimate for the small projector file.
            self.download_started = Some(Instant::now());
        }
        let total = progress.total.unwrap_or(0);
        let fraction = if total > 0 {
            (progress.downloaded as f32 / total as f32).min(1.0)
        } else {
            0.0
        };
        self.progress = fraction;
        let percent = (fraction * 100.0).round() as u32;
        let mut text =
            ui::progress_text_lang(self.lang, progress.downloaded, total, self.download_started);
        if self.download_file_total > 1 {
            text = fill(
                trf(self.lang, "Файл {} из {} • {}"),
                &[&progress.file_index, &self.download_file_total, &text],
            );
        }
        if progress.skipped {
            text.push_str(" • ");
            text.push_str(tr(self.lang, "уже на месте"));
        }
        self.download_text = text;
        self.status = if progress.done {
            tr(self.lang, "Модель: файл готов.").to_string()
        } else {
            tr(self.lang, "Скачиваем модель…").to_string()
        };
        let bucket = percent / 10;
        if progress.done
            || progress.skipped
            || self.download_last_percent.map(|last| last / 10) != Some(bucket)
        {
            self.download_last_percent = Some(percent);
            self.log(self.download_text.clone(), false);
        }
    }

    fn handle_event(&mut self, event: ProgressEvent) {
        match event {
            ProgressEvent::JobStarted { files, output_dir } => {
                self.job_files_total = files;
                self.job_file_index = 0;
                self.job_progress = 0.0;
                self.status = tr(self.lang, "Готовим документы…").to_string();
                self.log(format!("job: {files} file(s) -> {output_dir}"), false);
            }
            ProgressEvent::FileStarted { index, total, path } => {
                self.job_file_index = index;
                self.job_files_total = total;
                self.current_file = Some(file_name_of(&path));
                self.page = 0;
                self.page_total = 0;
                self.page_selected_index = 0;
                self.page_selected_total = 0;
                self.job_progress = if total > 0 {
                    ((index.saturating_sub(1)) as f32 / total as f32).min(0.99)
                } else {
                    0.0
                };
                self.status = fill(
                    trf(self.lang, "Файл {} из {}: {}"),
                    &[
                        &index,
                        &total,
                        &self.current_file.as_deref().unwrap_or(&path),
                    ],
                );
                self.log(format!("[{index}/{total}] {path}"), false);
            }
            ProgressEvent::PageStarted {
                page,
                total_pages,
                selected_index,
                selected_total,
                ..
            } => {
                self.page = page;
                self.page_total = total_pages;
                self.page_selected_index = selected_index;
                self.page_selected_total = selected_total;
                self.status = if selected_total > 0 && selected_total != total_pages {
                    fill(
                        trf(
                            self.lang,
                            "Страница {} из {} (выбрано {} из {}): распознаём…",
                        ),
                        &[&page, &total_pages, &selected_index, &selected_total],
                    )
                } else {
                    fill(
                        trf(self.lang, "Страница {} из {}: распознаём…"),
                        &[&page, &total_pages],
                    )
                };
                let files = self.job_files_total.max(1) as f32;
                let file_position = self.job_file_index.saturating_sub(1) as f32;
                let within = if selected_total > 0 {
                    selected_index.saturating_sub(1) as f32 / selected_total as f32
                } else {
                    0.0
                };
                self.job_progress = ((file_position + within) / files).clamp(0.0, 0.99);
            }
            ProgressEvent::PageFinished {
                page,
                chars,
                elapsed,
                ..
            } => {
                self.pages_done = self.pages_done.saturating_add(1);
                self.page_seconds_total += elapsed.as_secs_f64();
                self.log(
                    format!(
                        "  page {page}: {chars} chars in {:.1}s",
                        elapsed.as_secs_f64()
                    ),
                    false,
                );
                let files = self.job_files_total.max(1) as f32;
                let file_position = self.job_file_index.saturating_sub(1) as f32;
                let within = if self.page_selected_total > 0 {
                    self.page_selected_index as f32 / self.page_selected_total as f32
                } else {
                    0.0
                };
                self.job_progress = ((file_position + within) / files).clamp(0.0, 0.99);
            }
            ProgressEvent::PageFailed { page, error, .. } => {
                self.log(format!("  page {page}: FAILED: {error}"), true);
            }
            ProgressEvent::FileFinished {
                outputs,
                pages_ok,
                pages_failed,
                ..
            } => {
                self.log(
                    format!("  {pages_ok} page(s) ok, {pages_failed} failed"),
                    pages_failed > 0,
                );
                for output in outputs {
                    self.log(format!("  -> {output}"), false);
                }
                let files = self.job_files_total.max(1) as f32;
                self.job_progress = (self.job_file_index as f32 / files).clamp(0.0, 0.99);
                if self.job_files_total > 1 {
                    self.status = fill(
                        trf(self.lang, "Файл {} из {} готов."),
                        &[&self.job_file_index, &self.job_files_total],
                    );
                }
            }
            ProgressEvent::FileFailed { error, .. } => {
                self.log(format!("  FAILED: {error}"), true);
                self.status =
                    tr(self.lang, "Один файл не удался, остальные продолжаются.").to_string();
            }
            ProgressEvent::Log { level, message } => {
                let error = matches!(level, LogLevel::Error);
                self.log(message, error);
            }
            ProgressEvent::JobFinished {
                documents_ok,
                documents_failed,
                elapsed,
                cancelled,
            } => {
                let seconds = format!("{:.1}", elapsed.as_secs_f64());
                let suffix = if cancelled {
                    tr(self.lang, ", остановлено")
                } else {
                    ""
                };
                self.status = fill(
                    trf(self.lang, "Завершено за {} с: {} {}, {} не удалось{}"),
                    &[
                        &seconds,
                        &documents_ok,
                        &plural(
                            self.lang,
                            documents_ok as u64,
                            ["файл", "файла", "файлов"],
                            ["file", "files"],
                            "个文件",
                        ),
                        &documents_failed,
                        &suffix,
                    ],
                );
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (open, recognize, escape) = ctx.input_mut(|input| {
            (
                input.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::CTRL,
                    egui::Key::O,
                )),
                input.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::CTRL,
                    egui::Key::Enter,
                )),
                input.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        if open {
            if self.running || self.downloading || self.runtime_downloading {
                self.status = tr(
                    self.lang,
                    "Дождитесь окончания текущего действия, затем добавьте файлы.",
                )
                .to_string();
            } else {
                self.pick_files();
            }
        }
        if recognize {
            if self.can_start() {
                self.start();
            } else if let Some(blocker) = self.start_blocker() {
                self.status = blocker.to_string();
            }
        }
        if escape {
            if self.running {
                self.cancel_job();
            } else if self.show_help {
                self.show_help = false;
            }
        }
    }

    fn update_shots(&mut self, ctx: &egui::Context) {
        let started = self.started_at;
        if let Some(shot) = self.shot.as_mut() {
            demo::drive_screenshot(ctx, shot, started);
        }
    }
}

impl eframe::App for OcrApp {
    /// Runs before `egui_ctx.run`, with the previous frame's focus state in
    /// `ctx`. `egui-winit` swallows the Ctrl+V press when the clipboard holds an
    /// image, but the V release still arrives; the release detector below turns
    /// it into a flag handled at the start of the next `update`. The modifier
    /// release order does not matter: X11 may deliver the Ctrl release before
    /// the V release, so the detector must not require `modifiers.command` on
    /// the V release. Focus loss resets the tracked key state. Ctrl+Insert is
    /// turned into `Event::Copy`/`Cut` by egui-winit; the following Insert
    /// release is suppressed until a short deadline, or unconditionally while
    /// it still carries Ctrl (a long hold outlives the deadline), and the
    /// deadline is cleared earlier by any delivered key press. No clipboard
    /// access and no status changes happen here.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let paste = paste_release_detected(
            &raw_input.events,
            &mut self.v_key_down,
            &mut self.insert_down,
            &mut self.insert_shift,
            &mut self.suppress_insert_until,
        );
        if paste && !ctx.wants_keyboard_input() {
            self.paste_requested = true;
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if std::mem::take(&mut self.paste_requested) {
            self.paste_clipboard_image();
        }
        if self.last_title_lang != Some(self.lang) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(self.lang.title().to_string()));
            self.last_title_lang = Some(self.lang);
        }
        self.poll();
        self.poll_preload();
        self.maybe_refresh_setup();
        self.maybe_start_preload();

        // Accept files dropped onto the window.
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            self.add_paths(dropped);
            self.status = fill(
                trf(
                    self.lang,
                    "Добавлено в список: {}. Выберите папку и нажмите «Распознать».",
                ),
                &[&self.inputs.len()],
            );
        }

        self.handle_shortcuts(ctx);
        if let Some(theme) = self.forced_theme {
            ctx.set_theme(theme);
        }
        ui::draw(self, ctx);
        self.update_shots(ctx);

        if self.running || self.downloading || self.runtime_downloading || self.shot.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.preloading {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

/// How long `Drop` waits for the worker. Tests use a short timeout so the
/// timeout branch does not cost five seconds per run.
fn drop_wait() -> Duration {
    if cfg!(test) {
        Duration::from_millis(50)
    } else {
        Duration::from_secs(5)
    }
}

impl Drop for OcrApp {
    /// Closing the window must stop the sidecar before the process exits. The
    /// Windows job object would kill it anyway; this also covers a normal exit
    /// where the worker is waiting on a long HTTP request. A running model
    /// download is cancelled and its `.part` file is left for resume.
    ///
    /// Pasting cleanup is fail-safe: pasted PNGs and the session folder are
    /// removed only after the worker actually finished (`Done`/`Disconnected`).
    /// On a timeout the worker may still be reading the file, so the session is
    /// left for the next startup cleanup.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.download_cancel.store(true, Ordering::SeqCst);
        self.runtime_cancel.store(true, Ordering::SeqCst);
        if let Some(cancel) = self.preload_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        // The preloaded sidecar belongs to this window: kill it now, even if a
        // job still holds another Arc. The Windows job object is the last-resort
        // backstop if this process dies abruptly.
        if let Some(server) = self.preloaded.take() {
            server.kill();
        }
        self.preload_rx = None;
        let mut finished = true;
        if let Some(rx) = self.rx.take() {
            let deadline = std::time::Instant::now() + drop_wait();
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    finished = false;
                    break;
                }
                match rx.recv_timeout(left) {
                    Ok(Msg::Done(_)) | Ok(Msg::DownloadDone(_)) | Ok(Msg::RuntimeDone(_)) => break,
                    Ok(_) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        finished = false;
                        break;
                    }
                }
            }
        }
        if finished {
            // The job has finished/cancelled, so no worker is reading the
            // pasted PNGs anymore. Best-effort removal keeps PII out of the
            // cache folder after the window closes.
            clipboard::remove_files(&self.pasted);
            self.clipboard_lock = None;
            if let Some(session) = self.clipboard_session.take() {
                let _ = std::fs::remove_dir_all(&session);
            }
        }
    }
}

fn non_empty_path(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

#[cfg(test)]
fn is_pdf_input(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false)
}

fn file_name_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// How long an `Event::Copy`/`Event::Cut` (egui-winit's Ctrl+Insert
/// translation) may suppress the following Insert release when the release no
/// longer carries Ctrl. A Copy/Cut without a matching C/X release (context
/// menu, programmatic copy, lost keyup) must not swallow a later Shift+Insert:
/// once the deadline has passed, the release pastes. The Ctrl modifier on the
/// release itself is authoritative, so a Ctrl+Insert hold longer than this
/// grace never pastes.
const INSERT_RELEASE_SUPPRESS_GRACE: Duration = Duration::from_secs(1);

/// Detect a paste key release in `events` and track plain V presses.
///
/// `egui-winit` 0.31 handles the Ctrl+V press itself: when the clipboard holds
/// an image it pushes no event for the press, but the V release is still
/// forwarded. A plain V keypress sends both press and release, so the helper
/// remembers `v_key_down`; without that state, every plain V release (for
/// example while typing outside a text field) would look like a paste.
///
/// The V release triggers paste even when `modifiers` is empty: on X11
/// `xdotool key --clearmodifiers ctrl+v` releases Ctrl before V, so the V
/// release carries no command modifier. `Key::Paste` covers platforms with a
/// dedicated paste key. Shift+Insert is the Windows paste shortcut that
/// `egui-winit` also treats as paste (`is_paste_command`): its press records
/// Shift, so the release still pastes after Shift is released first.
///
/// Ctrl+Insert becomes `Event::Copy`/`Cut`; the following Insert release is
/// suppressed while it still carries Ctrl (however long the key was held) or
/// until `suppress_insert_until`. A C/X release, any delivered key press or
/// focus loss clears the deadline earlier, and an expired deadline never
/// suppresses a release that lost Ctrl.
fn paste_release_detected(
    events: &[egui::Event],
    v_key_down: &mut bool,
    insert_down: &mut bool,
    insert_shift: &mut bool,
    suppress_insert_until: &mut Option<Instant>,
) -> bool {
    let now = Instant::now();
    let mut paste = false;
    for event in events {
        match event {
            egui::Event::Copy | egui::Event::Cut => {
                // egui-winit translates Ctrl+Insert into Copy/Cut and swallows
                // the Insert press. Suppress exactly the following Insert
                // release while the deadline is valid; any delivered key press
                // clears the deadline first.
                *suppress_insert_until = Some(now + INSERT_RELEASE_SUPPRESS_GRACE);
            }
            egui::Event::WindowFocused(false) => {
                // Focus loss can swallow the matching release; a stale press
                // must not turn the next unrelated release into a paste.
                *v_key_down = false;
                *insert_down = false;
                *insert_shift = false;
                *suppress_insert_until = None;
            }
            egui::Event::Key {
                key,
                pressed,
                modifiers,
                ..
            } => match (*key, *pressed) {
                (egui::Key::V, true) => {
                    *v_key_down = true;
                    *suppress_insert_until = None;
                }
                (egui::Key::V, false) => {
                    // No matching press means the press was swallowed by
                    // egui-winit because it was an image paste (Ctrl+V), not a
                    // plain V keypress.
                    if !*v_key_down {
                        paste = true;
                    }
                    *v_key_down = false;
                }
                (egui::Key::Insert, true) => {
                    // A delivered Insert press is a real Insert/Shift+Insert,
                    // not the swallowed Ctrl+Insert that produced Copy/Cut.
                    *suppress_insert_until = None;
                    *insert_down = true;
                    *insert_shift = modifiers.shift;
                }
                (_, true) => {
                    // Any other delivered key press (for example a modifier
                    // arriving as a key event) means the Copy/Cut no longer
                    // owns the upcoming Insert release.
                    *suppress_insert_until = None;
                }
                (egui::Key::C | egui::Key::X, false) => {
                    // Ctrl+C/Ctrl+X deliver their letter release after
                    // Event::Copy/Cut; that release identifies a real copy/cut,
                    // not Ctrl+Insert, so a later Shift+Insert may paste.
                    *suppress_insert_until = None;
                }
                (egui::Key::Insert, false) => {
                    // A swallowed press means egui-winit handled Shift+Insert
                    // itself. A delivered press only pastes when Shift was
                    // held at press time, even if it was released before
                    // Insert. The release still carrying Ctrl is egui-winit's
                    // Ctrl+Insert translation even when a long hold outlived
                    // the Copy/Cut deadline, so Ctrl suppresses it by itself;
                    // a valid Copy/Cut deadline suppresses the release that
                    // lost Ctrl; an expired deadline (no C/X release arrived)
                    // lets the next Shift+Insert paste again.
                    let suppressed =
                        modifiers.ctrl || suppress_insert_until.is_some_and(|until| now <= until);
                    *suppress_insert_until = None;
                    if !suppressed
                        && cfg!(target_os = "windows")
                        && (!*insert_down || *insert_shift)
                    {
                        paste = true;
                    }
                    *insert_down = false;
                    *insert_shift = false;
                }
                (egui::Key::Paste, false) => paste = true,
                _ => {}
            },
            _ => {}
        }
    }
    paste
}

/// English/Chinese substitution for a Russian interface string.
///
/// Russian is the source language, so `Lang::Ru` returns `ru` unchanged. The
/// table holds every user-visible sentence of this file; an unknown key falls
/// back to Russian instead of panicking.
fn tr(lang: Lang, ru: &'static str) -> &'static str {
    let (en, zh) = match ru {
        "ocr-tool — не удалось запустить" => {
            ("ocr-tool — failed to start", "ocr-tool — 启动失败")
        }
        "Не удалось запустить окно.\n\n{}\n\nПолный журнал: {}" => (
            "Could not open the window.\n\n{}\n\nFull log: {}",
            "无法打开窗口。\n\n{}\n\n完整日志：{}",
        ),
        "Добавьте файлы — начнём с шага 1." => (
            "Add files to start at step 1.",
            "请添加文件，从第 1 步开始。",
        ),
        "Готово: {} {}, {} {}." => ("Done: {} {}, {} {}.", "完成：{} {}，{} {}。"),
        "Страница {} из {}: распознаём…" => (
            "Page {} of {}: recognizing…",
            "第 {} 页，共 {} 页：正在识别…",
        ),
        "Не удалось прочитать файл. Он не изменён. Выберите другой файл." => (
            "Could not read the file. It was not changed. Choose another file.",
            "无法读取文件。文件未被修改。请选择其他文件。",
        ),
        "Предзагрузка выключена." => ("Preload is off.", "预加载已关闭。"),
        "Движок предзагрузки остановился." => {
            ("The preloaded engine stopped.", "预加载引擎已停止。")
        }
        "Загружаем модель в память…" => (
            "Loading the model into memory…",
            "正在将模型加载到内存…",
        ),
        "Модель в памяти — первый документ начнётся быстрее." => (
            "Model in memory — the first document starts faster.",
            "模型已驻留内存——首个文档会更快开始。",
        ),
        "Предзагрузка не удалась — распознавание запустит движок само." => (
            "Preload failed — recognition will start the engine itself.",
            "预加载失败——识别时会自行启动引擎。",
        ),
        "Поток предзагрузки завершился без результата." => (
            "The preload thread exited without a result.",
            "预加载线程结束，但没有返回结果。",
        ),
        "Распознавание уже идёт." => ("Recognition is already running.", "识别正在进行中。"),
        "Дождитесь окончания загрузки." => {
            ("Wait for the download to finish.", "请等待下载完成。")
        }
        "Сначала добавьте файлы." => ("Add files first.", "请先添加文件。"),
        "Сначала подготовьте инструменты в карточке выше." => (
            "Set up the tools in the card above first.",
            "请先在上方卡片中准备好工具。",
        ),
        "Выберите папку для сохранения." => ("Choose an output folder.", "请选择保存文件夹。"),
        "Модель загружается в память…" => (
            "The model is loading into memory…",
            "模型正在加载到内存…",
        ),
        "Готовим документы…" => ("Preparing documents…", "正在准备文档…"),
        "Не могу создать папку для модели. Проверьте права доступа." => (
            "Cannot create the model folder. Check permissions.",
            "无法创建模型文件夹。请检查访问权限。",
        ),
        "Готовим загрузку…" => ("Preparing the download…", "正在准备下载…"),
        "Скачиваем модель…" => ("Downloading the model…", "正在下载模型…"),
        "Не могу создать папку для движка. Проверьте права доступа." => (
            "Cannot create the engine folder. Check permissions.",
            "无法创建引擎文件夹。请检查访问权限。",
        ),
        "Скачиваем движок…" => ("Downloading the engine…", "正在下载引擎…"),
        "Работа неожиданно остановилась. Документы не изменены. Подробности — в журнале." => (
            "The job stopped unexpectedly. Documents were not changed. See the log for details.",
            "任务意外停止。文档未被修改。详情见日志。",
        ),
        "Работа неожиданно остановилась. Подробности — в журнале." => (
            "The job stopped unexpectedly. See the log for details.",
            "任务意外停止。详情见日志。",
        ),
        "Загрузка модели остановилась. Проверьте интернет и повторите." => (
            "The model download stopped. Check your connection and try again.",
            "模型下载已中断。请检查网络后重试。",
        ),
        "Загрузка движка остановилась. Проверьте интернет и повторите." => (
            "The engine download stopped. Check your connection and try again.",
            "引擎下载已中断。请检查网络后重试。",
        ),
        "Остановлено. Уже готовые страницы сохранены." => (
            "Stopped. Pages already finished are saved.",
            "已停止。已完成的页面已保存。",
        ),
        "Готово с замечаниями: {} сохранено, {} не удалось. Подробности — в журнале." => (
            "Done with warnings: {} saved, {} failed. See the log for details.",
            "已完成，但有警告：已保存 {}，失败 {}。详情见日志。",
        ),
        "Модель готова. Можно продолжать." => (
            "The model is ready. You can continue.",
            "模型已就绪，可以继续。",
        ),
        "Файлы модели неполные. Нажмите «Заменить…», чтобы скачать заново." => (
            "The model files are incomplete. Press “Replace…” to download them again.",
            "模型文件不完整。请点击「替换…」重新下载。",
        ),
        "Движок и просмотр PDF готовы. Можно распознавать." => (
            "The engine and PDF viewer are ready. You can start recognizing.",
            "引擎和 PDF 查看器已就绪，可以开始识别。",
        ),
        "Загрузка движка остановлена. Часть файлов сохранена — при следующей попытке продолжим." => (
            "The engine download was stopped. Some files are saved — the next attempt will continue.",
            "引擎下载已停止。部分文件已保存，下次尝试将继续。",
        ),
        "Не удалось скачать движок. Проверьте подключение к интернету и повторите." => (
            "Could not download the engine. Check your internet connection and try again.",
            "无法下载引擎。请检查网络连接后重试。",
        ),
        "уже на месте" => ("already in place", "已存在"),
        "{}: готово." => ("{}: done.", "{}：完成。"),
        "Файл {} из {} • {}" => ("File {} of {} • {}", "文件 {} / {} • {}"),
        "Модель: файл готов." => ("Model: file is ready.", "模型：文件已就绪。"),
        "Файл {} из {}: {}" => ("File {} of {}: {}", "文件 {} / {}：{}"),
        "Страница {} из {} (выбрано {} из {}): распознаём…" => (
            "Page {} of {} (selected {} of {}): recognizing…",
            "第 {} 页，共 {} 页（所选 {} / {}）：正在识别…",
        ),
        "Файл {} из {} готов." => ("File {} of {} ready.", "文件 {} / {} 已完成。"),
        "Один файл не удался, остальные продолжаются." => (
            "One file failed; the rest continue.",
            "一个文件失败，其余继续。",
        ),
        "Завершено за {} с: {} {}, {} не удалось{}" => (
            "Finished in {} s: {} {}, {} failed{}",
            "耗时 {} 秒：{} {}，失败 {}{}",
        ),
        ", остановлено" => (", stopped", "，已停止"),
        "Дождитесь окончания текущего действия, затем добавьте файлы." => (
            "Wait for the current action to finish, then add files.",
            "请等待当前操作完成后再添加文件。",
        ),
        "Добавлено в список: {}. Выберите папку и нажмите «Распознать»." => (
            "Added to the list: {}. Choose a folder and press Recognize.",
            "已添加到列表：{}。请选择保存文件夹并点击「识别」。",
        ),
        "движок для видеокарты" => ("GPU engine", "显卡引擎"),
        "движок для процессора" => ("CPU engine", "处理器引擎"),
        "движок для Apple" => ("Apple engine", "Apple 引擎"),
        "просмотр PDF" => ("PDF viewer", "PDF 查看器"),
        "Не хватает движка распознавания. Скачайте его или укажите папку с движком." => (
            "The recognition engine is missing. Download it or choose the engine folder.",
            "缺少识别引擎。请下载或指定引擎文件夹。",
        ),
        "Движок есть, но не хватает просмотрщика PDF. Скачайте движок или укажите папку." => (
            "The engine is present, but the PDF viewer is missing. Download the engine or choose its folder.",
            "引擎已存在，但缺少 PDF 查看器。请下载引擎或指定文件夹。",
        ),
        "Движок и просмотр PDF готовы." => (
            "The engine and PDF viewer are ready.",
            "引擎和 PDF 查看器已就绪。",
        ),
        "Загрузка остановлена. Следующая попытка продолжится с места остановки." => (
            "The download was stopped. The next attempt will resume where it left off.",
            "下载已停止。下次尝试将从断点继续。",
        ),
        "Файлы модели повреждены или отличаются. Нажмите «Заменить…», чтобы скачать заново." => (
            "The model files are damaged or different. Press “Replace…” to download them again.",
            "模型文件已损坏或内容不符。请点击「替换…」重新下载。",
        ),
        "Не удалось скачать модель. Проверьте подключение к интернету и повторите." => (
            "Could not download the model. Check your internet connection and try again.",
            "无法下载模型。请检查网络连接后重试。",
        ),
        "Не хватает модели распознавания. Скачайте её (около 3,4 ГБ) или укажите папку с моделью." => (
            "The recognition model is missing. Download it (about 3.4 GB) or choose the model folder.",
            "缺少识别模型。请下载（约 3.4 GB）或指定模型文件夹。",
        ),
        "Не хватает движка распознавания. Скачайте его (около 69 МБ) или укажите папку с движком." => (
            "The recognition engine is missing. Download it (about 69 MB) or choose the engine folder.",
            "缺少识别引擎。请下载（约 69 MB）或指定引擎文件夹。",
        ),
        "Для PDF нужен просмотрщик PDF. Скачайте движок или укажите папку, где он уже есть." => (
            "PDFs need the PDF viewer. Download the engine or choose the folder where it already is.",
            "处理 PDF 需要 PDF 查看器。请下载引擎，或指定其所在文件夹。",
        ),
        "Не могу писать в эту папку. Выберите другую папку." => (
            "Cannot write to this folder. Choose another folder.",
            "无法写入此文件夹。请选择其他文件夹。",
        ),
        "PDF защищён паролем. Введите пароль в разделе «PDF-ПАРОЛЬ»." => (
            "The PDF is password-protected. Enter the password in the “PDF PASSWORD” section.",
            "该 PDF 受密码保护。请在「PDF 密码」部分输入密码。",
        ),
        "Не получилось разобрать номера страниц. Укажите их так: 1-5,7 — или оставьте поле пустым." => (
            "Could not parse the page numbers. Enter them like 1-5,7 — or leave the field empty.",
            "无法解析页码。请按 1-5,7 的格式填写，或留空。",
        ),
        "Распознавание заняло слишком много времени. Попробуйте ещё раз или уменьшите число страниц." => (
            "Recognition took too long. Try again or reduce the number of pages.",
            "识别耗时过长。请重试或减少页数。",
        ),
        "Не получилось завершить распознавание. Документы не изменены. Попробуйте ещё раз." => (
            "Could not finish recognition. Documents were not changed. Try again.",
            "未能完成识别。文档未被修改。请重试。",
        ),
        "Подождите…" => ("Please wait…", "请稍候…"),
        "{} {} {} — проверьте папку и нажмите «Распознать»." => (
            "{} {} {} ready — check the folder and press Recognize.",
            "{} {}{}——请检查保存文件夹，然后点击「识别」。",
        ),
        _ => return ru,
    };
    match lang {
        Lang::En => en,
        Lang::Zh => zh,
        Lang::Ru => ru,
    }
}

/// Same table for sentences with `{}` placeholders.
///
/// The number and order of the placeholders must match the Russian source;
/// render the result with [`fill`].
fn trf(lang: Lang, ru: &'static str) -> &'static str {
    tr(lang, ru)
}

/// Minimal runtime replacement for `format!`: fills successive `{}` slots.
fn fill(template: &str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    for arg in args {
        let Some((head, tail)) = rest.split_once("{}") else {
            break;
        };
        out.push_str(head);
        out.push_str(&arg.to_string());
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn result_text(lang: Lang, files: usize, pages: usize) -> String {
    fill(
        trf(lang, "Готово: {} {}, {} {}."),
        &[
            &files,
            &plural(
                lang,
                files as u64,
                ["файл", "файла", "файлов"],
                ["file", "files"],
                "个文件",
            ),
            &pages,
            &plural(
                lang,
                pages as u64,
                ["страница", "страницы", "страниц"],
                ["page", "pages"],
                "页",
            ),
        ],
    )
}

fn format_pages(lang: Lang, pages: usize) -> String {
    format!(
        "{pages} {}",
        plural(
            lang,
            pages as u64,
            ["страница", "страницы", "страниц"],
            ["page", "pages"],
            "页"
        )
    )
}

fn runtime_component_label(lang: Lang, component: RuntimeComponent) -> &'static str {
    tr(
        lang,
        match component {
            RuntimeComponent::LlamaVulkan => "движок для видеокарты",
            RuntimeComponent::LlamaCpu => "движок для процессора",
            RuntimeComponent::LlamaMetal => "движок для Apple",
            RuntimeComponent::Pdfium => "просмотр PDF",
        },
    )
}

fn runtime_message(lang: Lang, runtime: &RuntimeStatus) -> String {
    let ru = if !runtime.llama_ready() {
        "Не хватает движка распознавания. Скачайте его или укажите папку с движком."
    } else if !runtime.pdfium_ready() {
        "Движок есть, но не хватает просмотрщика PDF. Скачайте движок или укажите папку."
    } else {
        "Движок и просмотр PDF готовы."
    };
    tr(lang, ru).to_string()
}

/// A model download that stopped because the existing canonical file has the
/// wrong size or SHA-256 requires the GUI Replace path, not only `--force`
/// (which is a CLI flag the GUI user cannot type).
fn download_needs_replace(error: &str) -> bool {
    error.contains("--force")
}

/// Status-bar text for a failed model download.
fn download_failure_status(lang: Lang, error: &str, cancelled: bool) -> String {
    let ru = if cancelled {
        "Загрузка остановлена. Следующая попытка продолжится с места остановки."
    } else if download_needs_replace(error) {
        "Файлы модели повреждены или отличаются. Нажмите «Заменить…», чтобы скачать заново."
    } else {
        "Не удалось скачать модель. Проверьте подключение к интернету и повторите."
    };
    tr(lang, ru).to_string()
}

/// Map a full error chain to a user-facing cause and the action that fixes it.
fn classify_failure(error: &str) -> FailureKind {
    let lower = error.to_ascii_lowercase();
    if lower.contains("model files not found")
        || (lower.contains("model") && lower.contains("incomplete"))
        || (lower.contains("model directory") && lower.contains("cannot find"))
    {
        FailureKind::Model
    } else if lower.contains("pdfium") {
        FailureKind::Pdfium
    } else if lower.contains("llama-server") || lower.contains("runtime not found") {
        FailureKind::Runtime
    } else if lower.contains("cannot create output")
        || lower.contains("output directory")
        || lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("os error 5")
        || (lower.contains("denied") && lower.contains("write"))
    {
        FailureKind::Output
    } else if lower.contains("invalid --pages") || lower.contains("invalid page") {
        FailureKind::Pages
    } else if lower.contains("password") || lower.contains("encrypted") {
        FailureKind::Password
    } else if lower.contains("input does not exist")
        || lower.contains("unsupported input")
        || lower.contains("no supported files")
        || lower.contains("cannot walk")
        || lower.contains("cannot read")
        || lower.contains("no input files")
    {
        FailureKind::File
    } else if lower.contains("timed out") || lower.contains("timeout") {
        FailureKind::Timeout
    } else {
        FailureKind::Unknown
    }
}

/// Short sentence for the main status. The raw chain (for example `os error 3`)
/// goes to the log only; the main status must stay actionable on the first run.
fn friendly_failure(lang: Lang, error: &str) -> String {
    let ru = match classify_failure(error) {
        FailureKind::Model => {
            "Не хватает модели распознавания. Скачайте её (около 3,4 ГБ) или укажите \
             папку с моделью."
        }
        FailureKind::Runtime => {
            "Не хватает движка распознавания. Скачайте его (около 69 МБ) или укажите \
             папку с движком."
        }
        FailureKind::Pdfium => {
            "Для PDF нужен просмотрщик PDF. Скачайте движок или укажите папку, где он \
             уже есть."
        }
        FailureKind::File => "Не удалось прочитать файл. Он не изменён. Выберите другой файл.",
        FailureKind::Output => "Не могу писать в эту папку. Выберите другую папку.",
        FailureKind::Password => "PDF защищён паролем. Введите пароль в разделе «PDF-ПАРОЛЬ».",
        FailureKind::Pages => {
            "Не получилось разобрать номера страниц. Укажите их так: 1-5,7 — или \
             оставьте поле пустым."
        }
        FailureKind::Timeout => {
            "Распознавание заняло слишком много времени. Попробуйте ещё раз или \
             уменьшите число страниц."
        }
        FailureKind::Unknown => {
            "Не получилось завершить распознавание. Документы не изменены. Попробуйте \
             ещё раз."
        }
    };
    tr(lang, ru).to_string()
}

/// Bottom-bar sentence for the derived phase. Pure so the declensions and the
/// empty/idle/result wording can be unit-tested without a window.
#[cfg(test)]
fn status_text(phase: StatusPhase, detail: &str) -> String {
    status_text_lang(Lang::Ru, phase, detail)
}

/// Language-aware bottom-bar sentence. The UI calls this with `app.lang`.
pub(crate) fn status_text_lang(lang: Lang, phase: StatusPhase, detail: &str) -> String {
    match phase {
        StatusPhase::Empty => tr(lang, "Добавьте файлы — начнём с шага 1.").to_string(),
        StatusPhase::Idle(files) => {
            let noun = plural(
                lang,
                files as u64,
                ["файл", "файла", "файлов"],
                ["file", "files"],
                "个文件",
            );
            // "1 файл готов" vs "2 файла готовы" (ru), "1 file is ready" vs
            // "2 files are ready" (en); Chinese appends a fixed predicate.
            let verb = match lang {
                Lang::Ru => {
                    if noun == "файл" {
                        "готов"
                    } else {
                        "готовы"
                    }
                }
                Lang::En => {
                    if files == 1 {
                        "is"
                    } else {
                        "are"
                    }
                }
                Lang::Zh => "已就绪",
            };
            fill(
                trf(lang, "{} {} {} — проверьте папку и нажмите «Распознать»."),
                &[&files, &noun, &verb],
            )
        }
        StatusPhase::Running | StatusPhase::Notice | StatusPhase::Error => {
            let detail = detail.trim();
            if detail.is_empty() {
                tr(lang, "Подождите…").to_string()
            } else {
                detail.to_string()
            }
        }
        StatusPhase::Result {
            cancelled: true, ..
        } => tr(lang, "Остановлено. Уже готовые страницы сохранены.").to_string(),
        StatusPhase::Result {
            files,
            pages,
            cancelled: false,
        } => result_text(lang, files, pages),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_app::runtime_pdfium_candidate;

    #[test]
    fn status_text_handles_empty_idle_result_and_error_states() {
        assert_eq!(
            status_text(StatusPhase::Empty, ""),
            "Добавьте файлы — начнём с шага 1."
        );
        assert_eq!(
            status_text(StatusPhase::Idle(1), ""),
            "1 файл готов — проверьте папку и нажмите «Распознать»."
        );
        assert_eq!(
            status_text(StatusPhase::Idle(2), ""),
            "2 файла готовы — проверьте папку и нажмите «Распознать»."
        );
        assert_eq!(
            status_text(StatusPhase::Idle(5), ""),
            "5 файлов готовы — проверьте папку и нажмите «Распознать»."
        );
        assert_eq!(
            status_text(StatusPhase::Idle(11), ""),
            "11 файлов готовы — проверьте папку и нажмите «Распознать»."
        );
        assert_eq!(
            status_text(StatusPhase::Idle(21), ""),
            "21 файл готов — проверьте папку и нажмите «Распознать»."
        );

        assert_eq!(
            status_text(StatusPhase::Running, "Страница 2 из 5: распознаём…"),
            "Страница 2 из 5: распознаём…"
        );
        assert_eq!(
            status_text(StatusPhase::Notice, "Загрузка остановлена."),
            "Загрузка остановлена."
        );
        assert_eq!(
            status_text(StatusPhase::Error, "Не удалось прочитать файл."),
            "Не удалось прочитать файл."
        );

        assert_eq!(
            status_text(
                StatusPhase::Result {
                    files: 1,
                    pages: 1,
                    cancelled: false
                },
                "старый текст"
            ),
            "Готово: 1 файл, 1 страница."
        );
        assert_eq!(
            status_text(
                StatusPhase::Result {
                    files: 2,
                    pages: 5,
                    cancelled: false
                },
                "старый текст"
            ),
            "Готово: 2 файла, 5 страниц."
        );
        assert_eq!(
            status_text(
                StatusPhase::Result {
                    files: 1,
                    pages: 3,
                    cancelled: true
                },
                "старый текст"
            ),
            "Остановлено. Уже готовые страницы сохранены."
        );
    }

    #[test]
    fn status_text_lang_localizes_empty_idle_and_result_phases() {
        assert_eq!(
            status_text_lang(Lang::En, StatusPhase::Empty, ""),
            "Add files to start at step 1."
        );
        assert_eq!(
            status_text_lang(Lang::En, StatusPhase::Idle(1), ""),
            "1 file is ready — check the folder and press Recognize."
        );
        assert_eq!(
            status_text_lang(Lang::En, StatusPhase::Idle(5), ""),
            "5 files are ready — check the folder and press Recognize."
        );
        assert_eq!(
            status_text_lang(Lang::Zh, StatusPhase::Idle(2), ""),
            "2 个文件已就绪——请检查保存文件夹，然后点击「识别」。"
        );
        assert_eq!(
            status_text_lang(
                Lang::En,
                StatusPhase::Result {
                    files: 2,
                    pages: 5,
                    cancelled: false
                },
                ""
            ),
            "Done: 2 files, 5 pages."
        );
        assert_eq!(
            status_text_lang(
                Lang::Zh,
                StatusPhase::Result {
                    files: 1,
                    pages: 3,
                    cancelled: false
                },
                ""
            ),
            "完成：1 个文件，3 页。"
        );
        assert_eq!(
            status_text_lang(
                Lang::Zh,
                StatusPhase::Result {
                    files: 1,
                    pages: 3,
                    cancelled: true
                },
                ""
            ),
            "已停止。已完成的页面已保存。"
        );
    }

    #[test]
    fn friendly_failure_localizes_english_and_chinese() {
        assert_eq!(
            friendly_failure(Lang::En, "PDFium not found: no PDFium library"),
            "PDFs need the PDF viewer. Download the engine or choose the folder where it already is."
        );
        assert_eq!(
            friendly_failure(Lang::Zh, "something unexpected"),
            "未能完成识别。文档未被修改。请重试。"
        );
        for lang in [Lang::En, Lang::Zh] {
            let message = friendly_failure(lang, "input does not exist: C:\\gone\\scan.pdf");
            assert!(
                !message.chars().any(|ch| ('А'..='я').contains(&ch)),
                "a non-Russian message must not contain Cyrillic: {message}"
            );
        }
    }

    #[test]
    fn download_failure_status_is_localized() {
        assert_eq!(
            download_failure_status(Lang::En, "download cancelled", true),
            "The download was stopped. The next attempt will resume where it left off."
        );
        assert_eq!(
            download_failure_status(Lang::Zh, "network down", false),
            "无法下载模型。请检查网络连接后重试。"
        );
    }

    #[test]
    fn status_phase_follows_busy_error_notice_and_idle_states() {
        let mut app = OcrApp::new();
        app.inputs.push(JobInput::new("scan.pdf", false));
        assert_eq!(app.status_phase(), StatusPhase::Idle(1));

        app.running = true;
        assert_eq!(app.status_phase(), StatusPhase::Running);

        app.running = false;
        app.last_error = Some("Не удалось прочитать файл.".to_string());
        assert_eq!(app.status_phase(), StatusPhase::Error);

        app.last_error = None;
        app.download_notice = true;
        assert_eq!(app.status_phase(), StatusPhase::Notice);

        app.download_notice = false;
        app.inputs.clear();
        assert_eq!(app.status_phase(), StatusPhase::Empty);
    }

    #[test]
    fn per_folder_recursion_uses_the_global_default_only_for_new_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("scans");
        std::fs::create_dir(&folder).unwrap();
        let file = tmp.path().join("scan.pdf");
        std::fs::write(&file, b"x").unwrap();

        let mut app = OcrApp::new();
        app.recursive = true;
        app.add_paths([folder.clone()]);
        assert_eq!(app.inputs.len(), 1);
        assert!(
            app.inputs[0].recursive,
            "a new folder takes the current global default"
        );

        app.inputs[0].recursive = false;
        app.add_paths([folder.clone()]);
        assert_eq!(app.inputs.len(), 1, "a duplicate folder keeps one item");
        assert!(
            !app.inputs[0].recursive,
            "a duplicate must keep its per-item flag"
        );

        app.add_paths([file]);
        assert_eq!(app.inputs.len(), 2);
        assert!(
            !app.inputs[1].recursive,
            "files never recurse, even when the global default is on"
        );
    }

    #[test]
    fn paste_is_rejected_while_a_job_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        for busy in 0..3 {
            let mut app = OcrApp::new();
            app.lang = Lang::Ru;
            match busy {
                0 => app.running = true,
                1 => app.downloading = true,
                _ => app.runtime_downloading = true,
            }
            let mut read_called = false;

            app.paste_clipboard_image_with(
                || {
                    read_called = true;
                    Ok(None)
                },
                tmp.path(),
            );

            assert!(
                app.status.contains("Дождитесь"),
                "a busy paste must be refused with the wait message: {}",
                app.status
            );
            assert!(!read_called, "a busy paste must not read the clipboard");
            assert!(app.pasted.is_empty(), "a refused paste must not own a file");
            assert!(
                app.inputs.is_empty(),
                "a refused paste must not add anything to the list"
            );
        }
    }

    #[test]
    fn paste_without_an_image_reports_it_without_touching_the_list() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = OcrApp::new();
        app.lang = Lang::Ru;

        app.paste_clipboard_image_with(|| Ok(None), tmp.path());

        assert!(app.status.contains("В буфере нет изображения"));
        assert!(app.inputs.is_empty());
        assert!(app.pasted.is_empty());
    }

    #[test]
    fn paste_read_error_is_reported_and_logged() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = OcrApp::new();
        app.lang = Lang::Ru;

        app.paste_clipboard_image_with(
            || Err(anyhow::anyhow!("clipboard backend failed")),
            tmp.path(),
        );

        assert!(app.status.contains("Не удалось прочитать буфер обмена"));
        assert!(
            app.logs
                .iter()
                .any(|line| line.error && line.text.contains("cannot read the clipboard")),
            "the raw error must be in the log: {:?}",
            app.logs.iter().map(|line| &line.text).collect::<Vec<_>>()
        );
        assert!(app.inputs.is_empty());
        assert!(app.pasted.is_empty());
    }

    #[test]
    fn paste_save_error_keeps_the_list_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = OcrApp::new();
        app.lang = Lang::Ru;

        app.paste_clipboard_image_with(
            || {
                Ok(Some(clipboard::ClipboardImage {
                    width: 2,
                    height: 2,
                    rgba: vec![0; 3],
                }))
            },
            tmp.path(),
        );

        assert!(app
            .status
            .contains("Не удалось сохранить изображение из буфера"));
        assert!(app.inputs.is_empty());
        assert!(app.pasted.is_empty());
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "an invalid buffer must not leave a file behind"
        );
    }

    #[test]
    fn paste_success_adds_the_png_to_inputs_and_pasted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = OcrApp::new();
        app.lang = Lang::Ru;

        app.paste_clipboard_image_with(
            || {
                Ok(Some(clipboard::ClipboardImage {
                    width: 2,
                    height: 2,
                    rgba: vec![0x10, 0x20, 0x30, 0xFF].repeat(4),
                }))
            },
            tmp.path(),
        );

        assert_eq!(app.pasted.len(), 1);
        let path = &app.pasted[0];
        assert!(path.exists(), "the pasted PNG must exist");
        assert!(app.inputs.iter().any(|input| &input.path == path));
        assert!(app.status.contains("Изображение из буфера добавлено"));
    }

    #[test]
    fn drop_removes_files_pasted_during_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let pasted = tmp.path().join("clipboard-1.png");
        let other = tmp.path().join("scan.pdf");
        std::fs::write(&pasted, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();

        let mut app = OcrApp::new();
        app.pasted.push(pasted.clone());
        app.inputs.push(JobInput::new(pasted.clone(), false));
        drop(app);

        assert!(
            !pasted.exists(),
            "a pasted PNG must be removed when the window closes"
        );
        assert!(
            other.exists(),
            "closing the window must not touch ordinary inputs"
        );
    }

    #[test]
    fn drop_keeps_pasted_files_when_the_worker_is_still_running() {
        let tmp = tempfile::tempdir().unwrap();
        let pasted = tmp.path().join("clipboard-1.png");
        let session = tmp.path().join("session-1-1");
        std::fs::write(&pasted, b"x").unwrap();
        std::fs::create_dir(&session).unwrap();

        let mut app = OcrApp::new();
        app.pasted.push(pasted.clone());
        app.clipboard_session = Some(session.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        app.rx = Some(rx);
        drop(app);

        assert!(
            pasted.exists(),
            "a timed-out worker may still be reading the pasted file"
        );
        assert!(session.exists(), "the session folder must be kept");
        drop(tx);
    }

    #[test]
    fn language_switch_ignores_the_same_language_and_clears_transient_text() {
        let mut app = OcrApp::new();
        app.status = "старый статус".to_string();
        app.last_error = Some("старая ошибка".to_string());
        app.last_error_kind = FailureKind::File;

        let current = app.lang;
        app.set_language(current);
        assert_eq!(app.status, "старый статус");
        assert!(app.last_error.is_some());

        app.set_language(current.next());
        assert_eq!(app.lang, current.next());
        assert!(app.status.is_empty());
        assert_eq!(app.last_error, None);
        assert_eq!(app.last_error_kind, FailureKind::Unknown);
    }

    #[test]
    fn done_guard_reports_a_panicking_worker() {
        let (tx, rx) = std::sync::mpsc::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = DoneGuard::new(tx.clone());
            panic!("boom");
        }));
        assert!(result.is_err());
        match rx.try_recv() {
            Ok(Msg::Done(Err(message))) => assert!(message.contains("panicked"), "{message}"),
            Ok(Msg::Done(Ok(_))) => panic!("unexpected success"),
            Ok(Msg::Event(_))
            | Ok(Msg::Download(_))
            | Ok(Msg::DownloadDone(_))
            | Ok(Msg::Runtime(_))
            | Ok(Msg::RuntimeDone(_))
            | Ok(Msg::PreloadDone(_)) => {
                panic!("unexpected message")
            }
            Err(error) => panic!("no Done message: {error}"),
        }
    }

    #[test]
    fn done_guard_does_not_duplicate_done() {
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let mut guard = DoneGuard::new(tx);
            guard.finish(Err("real error".to_string()));
        }
        assert!(matches!(rx.try_recv(), Ok(Msg::Done(Err(_)))));
        assert!(rx.try_recv().is_err(), "exactly one Done message");
    }

    #[test]
    fn download_guard_reports_a_panicking_worker() {
        let (tx, rx) = std::sync::mpsc::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = DownloadGuard::new(tx.clone());
            panic!("boom");
        }));
        assert!(result.is_err());
        match rx.try_recv() {
            Ok(Msg::DownloadDone(Err(message))) => {
                assert!(message.contains("panicked"), "{message}")
            }
            _ => panic!("no DownloadDone message"),
        }
    }

    #[test]
    fn raw_os_errors_never_reach_the_status_bar() {
        let raw = "Model files not found in C:\\Users\\x\\AppData\\Local\\ocr-tool\\models\\chandra-ocr-2; use Download model or choose a folder: cannot read model directory C:\\Users\\x\\AppData\\Local\\ocr-tool\\models\\chandra-ocr-2: The system cannot find the path specified. (os error 3)";
        let status = friendly_failure(Lang::Ru, raw);
        assert!(!status.contains("os error"), "{status}");
        assert!(status.contains("модели"), "{status}");
        assert_eq!(classify_failure(raw), FailureKind::Model);

        let runtime = friendly_failure(
            Lang::Ru,
            "llama-server executable not found (device auto).\nSearched: C:\\runtime",
        );
        assert!(runtime.contains("движка"), "{runtime}");
        assert_eq!(
            classify_failure("llama-server executable not found"),
            FailureKind::Runtime
        );

        let pdfium = friendly_failure(
            Lang::Ru,
            "PDFium not found; choose the runtime folder or set OCR_PDFIUM: no PDFium library",
        );
        assert!(pdfium.contains("просмотрщик"), "{pdfium}");
        assert_eq!(classify_failure("PDFium not found"), FailureKind::Pdfium);

        assert_eq!(
            friendly_failure(Lang::Ru, "something unexpected\nsecond line"),
            "Не получилось завершить распознавание. Документы не изменены. Попробуйте ещё раз."
        );
    }

    #[test]
    fn common_failures_map_to_calm_russian_messages() {
        let output = friendly_failure(
            Lang::Ru,
            "cannot create output directory D:\\readonly: Access is denied. (os error 5)",
        );
        assert!(output.contains("папку"), "{output}");
        assert!(!output.contains("os error"), "{output}");
        assert_eq!(
            classify_failure("cannot create output directory D:\\readonly: Access is denied."),
            FailureKind::Output
        );

        let file = friendly_failure(Lang::Ru, "input does not exist: C:\\gone\\scan.pdf");
        assert!(file.contains("файл"), "{file}");
        assert_eq!(
            classify_failure("input does not exist: C:\\gone\\scan.pdf"),
            FailureKind::File
        );

        let pages = friendly_failure(Lang::Ru, "invalid --pages: 0");
        assert!(pages.contains("страниц"), "{pages}");

        let password = friendly_failure(Lang::Ru, "PDF is encrypted; a password is required");
        assert!(password.contains("паролем"), "{password}");

        let timeout = friendly_failure(Lang::Ru, "request timed out after 600 s");
        assert!(timeout.contains("времени"), "{timeout}");
    }

    #[test]
    fn runtime_guard_reports_a_panicking_worker() {
        let (tx, rx) = std::sync::mpsc::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RuntimeGuard::new(tx.clone());
            panic!("boom");
        }));
        assert!(result.is_err());
        match rx.try_recv() {
            Ok(Msg::RuntimeDone(Err(message))) => {
                assert!(message.contains("panicked"), "{message}")
            }
            _ => panic!("no RuntimeDone message"),
        }
    }

    #[test]
    fn preload_guard_reports_a_panicking_worker() {
        let (tx, rx) = std::sync::mpsc::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = PreloadGuard::new(tx.clone());
            panic!("boom");
        }));
        assert!(result.is_err());
        match rx.try_recv() {
            Ok(Msg::PreloadDone(Err(message))) => {
                assert!(message.contains("panicked"), "{message}")
            }
            _ => panic!("no PreloadDone message"),
        }
    }

    #[test]
    fn runtime_folder_text_editing_fills_paths_and_download_target() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime-folder");
        let pdfium = runtime_pdfium_candidate(&runtime);
        std::fs::create_dir_all(pdfium.parent().unwrap()).unwrap();
        std::fs::write(&pdfium, b"fake").unwrap();
        let server = ocr_app::runtime::server_exe_name();
        for sub in ["llama-vulkan", "llama-cpu"] {
            let dir = runtime.join(sub);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(server), b"fake").unwrap();
        }

        let mut app = OcrApp::new();
        app.runtime_dir = runtime.display().to_string();
        app.apply_runtime_dir_text();
        assert!(
            app.runtime.is_ready(),
            "typed runtime folder must drive discovery: {:?}",
            app.runtime
        );
        assert_eq!(app.target_runtime_dir(), runtime);
        assert_eq!(app.llama_dir, runtime.display().to_string());
        assert_eq!(app.pdfium, pdfium.display().to_string());

        app.runtime_dir.clear();
        app.apply_runtime_dir_text();
        assert_eq!(
            app.target_runtime_dir(),
            ocr_core::default_runtime_dir(),
            "an empty field downloads into the platform app-data runtime folder"
        );
    }

    #[test]
    fn runtime_folder_selection_fills_llama_and_pdfium() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("windows-x64");
        let pdfium = runtime_pdfium_candidate(&runtime);
        std::fs::create_dir_all(pdfium.parent().unwrap()).unwrap();
        std::fs::write(&pdfium, b"fake").unwrap();
        let llama = runtime.join("llama-cpu");
        std::fs::create_dir_all(&llama).unwrap();
        let server = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        std::fs::write(llama.join(server), b"fake").unwrap();

        let mut app = OcrApp::new();
        app.apply_runtime_dir(runtime.clone());
        assert_eq!(app.llama_dir, runtime.display().to_string());
        assert_eq!(app.pdfium, pdfium.display().to_string());
        assert!(app.runtime.pdfium_ready());
        assert!(
            app.runtime
                .llama
                .iter()
                .any(|candidate| candidate.exe.ends_with(Path::new("llama-cpu").join(server))),
            "candidates: {:?}",
            app.runtime.llama
        );
    }

    #[test]
    fn setup_complete_requires_pdfium_not_only_llama() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime");
        let llama = runtime.join("llama-cpu");
        std::fs::create_dir_all(&llama).unwrap();
        let server = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        std::fs::write(llama.join(server), b"fake").unwrap();

        let mut app = OcrApp::new();
        app.model_status = ModelStatus::Ready {
            dir: tmp.path().to_path_buf(),
            paths: ocr_core::ModelPaths {
                dir: tmp.path().to_path_buf(),
                model: tmp.path().join("model.gguf"),
                mmproj: tmp.path().join("mmproj.gguf"),
            },
            model_bytes: 0,
            mmproj_bytes: 0,
        };

        app.runtime = runtime_status(Some(&runtime), Some(&runtime.join("absent-pdfium")));
        assert!(app.runtime.llama_ready());
        assert!(
            !app.setup_complete(),
            "llama-server alone must not mark the setup complete without PDFium"
        );

        let pdfium = runtime_pdfium_candidate(&runtime);
        std::fs::create_dir_all(pdfium.parent().unwrap()).unwrap();
        std::fs::write(&pdfium, b"fake").unwrap();
        app.runtime = runtime_status(Some(&runtime), Some(&pdfium));
        assert!(app.runtime.pdfium_ready());
        assert_eq!(app.runtime.pdfium_source, ocr_app::PdfiumSource::Explicit);
        assert!(app.setup_complete());
    }

    #[test]
    fn force_required_download_error_points_at_the_replace_button() {
        let raw = "found C:\\models\\chandra-q4.gguf (1024 bytes) but the pinned \
                   chandra-ocr-2.Q4_K_M.gguf is 3066385440 bytes; pass --force to download \
                   the pinned file into C:\\models";
        assert!(download_needs_replace(raw));
        let status = download_failure_status(Lang::Ru, raw, false);
        assert!(status.contains("Заменить"), "{status}");
        assert!(!status.contains("--force"), "{status}");
        assert!(
            download_failure_status(Lang::Ru, "download cancelled", true).contains("остановлена")
        );
        assert_eq!(
            download_failure_status(Lang::Ru, "network down", false),
            "Не удалось скачать модель. Проверьте подключение к интернету и повторите."
        );
    }

    #[test]
    fn pdf_inputs_are_detected_for_the_pdfium_guard() {
        assert!(is_pdf_input(Path::new("a.PDF")));
        assert!(!is_pdf_input(Path::new("a.png")));
    }

    #[test]
    fn preload_key_changes_with_every_engine_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime");
        let llama = runtime.join("llama-cpu");
        std::fs::create_dir_all(&llama).unwrap();
        let server = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        std::fs::write(llama.join(server), b"fake").unwrap();
        let pdfium = runtime_pdfium_candidate(&runtime);
        std::fs::create_dir_all(pdfium.parent().unwrap()).unwrap();
        std::fs::write(&pdfium, b"fake").unwrap();

        let mut app = OcrApp::new();
        app.model_status = ModelStatus::Ready {
            dir: tmp.path().to_path_buf(),
            paths: ocr_core::ModelPaths {
                dir: tmp.path().to_path_buf(),
                model: tmp.path().join("model.gguf"),
                mmproj: tmp.path().join("mmproj.gguf"),
            },
            model_bytes: 0,
            mmproj_bytes: 0,
        };
        app.model_dir = tmp.path().display().to_string();
        app.runtime_dir = runtime.display().to_string();
        app.llama_dir = runtime.display().to_string();
        app.pdfium = pdfium.display().to_string();
        app.runtime = runtime_status(Some(&runtime), Some(&pdfium));
        assert!(app.setup_complete());

        let base = app.preload_key().expect("ready setup has a preload key");
        app.device = Device::Cpu;
        assert_ne!(app.preload_key().as_deref(), Some(base.as_str()));
        let after_device = app.preload_key().unwrap();
        app.image_max_tokens = ocr_engine::FAST_IMAGE_MAX_TOKENS;
        assert_ne!(app.preload_key().as_deref(), Some(after_device.as_str()));
        let after_quality = app.preload_key().unwrap();
        app.parallel_pages = 2;
        assert_ne!(app.preload_key().as_deref(), Some(after_quality.as_str()));
        let after_parallel = app.preload_key().unwrap();
        app.llama_dir = tmp.path().join("other-llama").display().to_string();
        assert_ne!(app.preload_key().as_deref(), Some(after_parallel.as_str()));
        let after_llama = app.preload_key().unwrap();
        app.model_dir = tmp.path().join("other-model").display().to_string();
        assert_ne!(app.preload_key().as_deref(), Some(after_llama.as_str()));
        let after_model = app.preload_key().unwrap();
        app.pdfium = tmp.path().join("other-pdfium.dll").display().to_string();
        assert_ne!(app.preload_key().as_deref(), Some(after_model.as_str()));
        let after_pdfium = app.preload_key().unwrap();
        app.timeout_secs += 30;
        assert_ne!(app.preload_key().as_deref(), Some(after_pdfium.as_str()));

        app.lang = Lang::Ru;
        app.inputs
            .push(JobInput::new(tmp.path().join("scan.pdf"), false));
        app.preloading = true;
        app.preload_error = None;
        assert_eq!(app.start_blocker(), Some("Модель загружается в память…"));
        app.preload_error = Some("boom".to_string());
        assert_eq!(
            app.start_blocker(),
            None,
            "a failed preload must not block Recognize forever"
        );
    }

    #[test]
    fn recognize_is_disabled_until_setup_files_and_folder_are_ready() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime");
        let llama = runtime.join("llama-cpu");
        std::fs::create_dir_all(&llama).unwrap();
        let server = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        std::fs::write(llama.join(server), b"fake").unwrap();
        let pdfium = runtime_pdfium_candidate(&runtime);
        std::fs::create_dir_all(pdfium.parent().unwrap()).unwrap();
        std::fs::write(&pdfium, b"fake").unwrap();

        let mut app = OcrApp::new();
        app.model_status = ModelStatus::Ready {
            dir: tmp.path().to_path_buf(),
            paths: ocr_core::ModelPaths {
                dir: tmp.path().to_path_buf(),
                model: tmp.path().join("model.gguf"),
                mmproj: tmp.path().join("mmproj.gguf"),
            },
            model_bytes: 0,
            mmproj_bytes: 0,
        };
        app.runtime = runtime_status(Some(&runtime), Some(&pdfium));
        app.lang = Lang::Ru;
        assert!(app.setup_complete());
        assert!(!app.can_start(), "no files yet");
        assert_eq!(app.start_blocker(), Some("Сначала добавьте файлы."));

        app.inputs
            .push(JobInput::new(tmp.path().join("scan.pdf"), false));
        assert!(app.can_start());
        assert_eq!(app.start_blocker(), None);

        app.output_dir.clear();
        assert!(!app.can_start(), "empty output folder disables Recognize");
        assert_eq!(app.start_blocker(), Some("Выберите папку для сохранения."));
    }

    #[test]
    fn keyboard_shortcuts_are_recognized() {
        let ctx = egui::Context::default();
        let press = |key: egui::Key, modifiers: egui::Modifiers| egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };

        ctx.begin_pass(press(egui::Key::O, egui::Modifiers::CTRL));
        let open = ctx.input_mut(|input| {
            input.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL,
                egui::Key::O,
            ))
        });
        let _ = ctx.end_pass();
        assert!(open, "Ctrl+O must be consumed as Add files");

        ctx.begin_pass(press(egui::Key::Enter, egui::Modifiers::CTRL));
        let recognize = ctx.input_mut(|input| {
            input.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL,
                egui::Key::Enter,
            ))
        });
        let _ = ctx.end_pass();
        assert!(recognize, "Ctrl+Enter must be consumed as Recognize");

        ctx.begin_pass(press(egui::Key::Escape, egui::Modifiers::NONE));
        let cancel =
            ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let _ = ctx.end_pass();
        assert!(cancel, "Esc must be consumed as Cancel");
    }

    fn key_event(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[derive(Default)]
    struct KeyState {
        v: bool,
        insert_down: bool,
        insert_shift: bool,
        suppress_insert_until: Option<Instant>,
    }

    impl KeyState {
        fn detect(&mut self, events: &[egui::Event]) -> bool {
            paste_release_detected(
                events,
                &mut self.v,
                &mut self.insert_down,
                &mut self.insert_shift,
                &mut self.suppress_insert_until,
            )
        }
    }

    #[test]
    fn paste_release_is_detected_when_the_press_was_swallowed() {
        let mut keys = KeyState::default();

        for modifiers in [egui::Modifiers::COMMAND, egui::Modifiers::NONE] {
            assert!(
                keys.detect(&[key_event(egui::Key::V, false, modifiers)]),
                "a V release without a forwarded press is an image paste, modifiers={modifiers:?}"
            );
            assert!(!keys.v);
        }

        assert!(keys.detect(&[key_event(egui::Key::Paste, false, egui::Modifiers::NONE)]));
        assert!(!keys.detect(&[key_event(egui::Key::Paste, true, egui::Modifiers::NONE)]));
        if cfg!(target_os = "windows") {
            assert!(
                keys.detect(&[key_event(egui::Key::Insert, false, egui::Modifiers::SHIFT)]),
                "a swallowed Shift+Insert press must paste on release"
            );
        }
    }

    #[test]
    fn a_forwarded_v_press_suppresses_the_release_paste() {
        let mut keys = KeyState::default();
        assert!(!keys.detect(&[
            key_event(egui::Key::V, true, egui::Modifiers::COMMAND),
            key_event(egui::Key::V, false, egui::Modifiers::NONE),
        ]));
        assert!(!keys.v);

        assert!(!keys.detect(&[key_event(egui::Key::V, true, egui::Modifiers::NONE)]));
        assert!(keys.v);
        assert!(!keys.detect(&[key_event(egui::Key::V, false, egui::Modifiers::NONE)]));
        assert!(!keys.v);
    }

    #[test]
    fn focus_loss_resets_stuck_paste_keys() {
        let mut keys = KeyState {
            v: true,
            insert_down: true,
            insert_shift: true,
            suppress_insert_until: Some(Instant::now() + Duration::from_secs(60)),
        };

        assert!(!keys.detect(&[egui::Event::WindowFocused(false)]));
        assert!(!keys.v && !keys.insert_down && !keys.insert_shift);
        assert!(keys.suppress_insert_until.is_none());
        assert!(
            keys.detect(&[key_event(egui::Key::V, false, egui::Modifiers::NONE)]),
            "after focus loss a lone V release is an image paste again"
        );
    }

    #[test]
    fn shift_insert_pastes_when_shift_is_released_first() {
        if cfg!(target_os = "windows") {
            let mut keys = KeyState::default();
            assert!(
                keys.detect(&[
                    key_event(egui::Key::Insert, true, egui::Modifiers::SHIFT),
                    key_event(egui::Key::Insert, false, egui::Modifiers::NONE),
                ]),
                "Shift+Insert must paste when Shift is released before Insert"
            );
            assert!(!keys.insert_down && !keys.insert_shift);
        }

        let mut keys = KeyState::default();
        assert!(
            !keys.detect(&[
                key_event(egui::Key::Insert, true, egui::Modifiers::NONE),
                key_event(egui::Key::Insert, false, egui::Modifiers::NONE),
            ]),
            "a plain Insert keypress must not paste"
        );
    }

    #[test]
    fn ctrl_insert_copy_does_not_paste() {
        let ctx = egui::Context::default();
        for event in [egui::Event::Copy, egui::Event::Cut] {
            let mut app = OcrApp::new();
            let mut raw = egui::RawInput {
                events: vec![
                    event,
                    key_event(egui::Key::Insert, false, egui::Modifiers::NONE),
                ],
                ..Default::default()
            };
            <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut raw);
            assert!(
                !app.paste_requested,
                "Ctrl+Insert (Copy/Cut) must not paste"
            );
        }
    }

    #[test]
    fn ctrl_insert_long_hold_does_not_paste() {
        let ctx = egui::Context::default();
        let mut app = OcrApp::new();
        let mut copy = egui::RawInput {
            events: vec![egui::Event::Copy],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut copy);
        // A long Ctrl+Insert hold: by the time the swallowed press's release
        // arrives, the Copy deadline has expired. The release still carries
        // Ctrl, so it must stay suppressed even without a valid deadline.
        app.suppress_insert_until = Some(Instant::now() - Duration::from_secs(1));
        let mut release = egui::RawInput {
            events: vec![key_event(egui::Key::Insert, false, egui::Modifiers::CTRL)],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut release);
        assert!(
            !app.paste_requested,
            "a Ctrl+Insert release after the deadline must not paste"
        );
    }

    #[test]
    fn ctrl_c_then_shift_insert_pastes() {
        if cfg!(target_os = "windows") {
            let mut keys = KeyState::default();
            assert!(
                keys.detect(&[
                    egui::Event::Copy,
                    key_event(egui::Key::C, false, egui::Modifiers::NONE),
                    key_event(egui::Key::Insert, false, egui::Modifiers::SHIFT),
                ]),
                "the C release after Copy must clear suppression for Shift+Insert"
            );
        }
    }

    #[test]
    fn ctrl_x_then_shift_insert_pastes() {
        if cfg!(target_os = "windows") {
            let mut keys = KeyState::default();
            assert!(
                keys.detect(&[
                    egui::Event::Cut,
                    key_event(egui::Key::X, false, egui::Modifiers::NONE),
                    key_event(egui::Key::Insert, false, egui::Modifiers::SHIFT),
                ]),
                "the X release after Cut must clear suppression for Shift+Insert"
            );
        }
    }

    #[test]
    fn plain_insert_after_copy_does_not_paste() {
        let mut keys = KeyState::default();
        assert!(!keys.detect(&[
            egui::Event::Copy,
            key_event(egui::Key::Insert, true, egui::Modifiers::NONE),
            key_event(egui::Key::Insert, false, egui::Modifiers::NONE),
        ]));
    }

    #[test]
    fn raw_input_hook_requests_paste_only_outside_text_fields() {
        let ctx = egui::Context::default();

        let mut app = OcrApp::new();
        let mut raw = egui::RawInput {
            events: vec![key_event(egui::Key::V, false, egui::Modifiers::NONE)],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut raw);
        assert!(
            app.paste_requested,
            "a swallowed Ctrl+V release must paste without keyboard focus"
        );

        let mut app = OcrApp::new();
        let mut raw = egui::RawInput {
            events: vec![
                key_event(egui::Key::V, true, egui::Modifiers::COMMAND),
                key_event(egui::Key::V, false, egui::Modifiers::COMMAND),
            ],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut raw);
        assert!(
            !app.paste_requested,
            "a forwarded V press/release is a normal keypress, not a paste"
        );

        let mut app = OcrApp::new();
        let mut press = egui::RawInput {
            events: vec![key_event(egui::Key::V, true, egui::Modifiers::NONE)],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut press);
        let mut release = egui::RawInput {
            events: vec![key_event(egui::Key::V, false, egui::Modifiers::NONE)],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut release);
        assert!(
            !app.paste_requested,
            "a V press in an earlier hook call still marks the release as a plain keypress"
        );

        let mut text = String::new();
        ctx.begin_pass(egui::RawInput::default());
        egui::CentralPanel::default().show(&ctx, |ui| {
            let response = ui.add(egui::TextEdit::singleline(&mut text));
            response.request_focus();
        });
        let _ = ctx.end_pass();
        assert!(
            ctx.wants_keyboard_input(),
            "a focused TextEdit must report keyboard input"
        );

        let mut app = OcrApp::new();
        let mut raw = egui::RawInput {
            events: vec![key_event(egui::Key::V, false, egui::Modifiers::NONE)],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut raw);
        assert!(
            !app.paste_requested,
            "Ctrl+V in a text field must stay with the text widget"
        );

        let mut app = OcrApp::new();
        let mut raw = egui::RawInput {
            events: vec![
                egui::Event::Copy,
                key_event(egui::Key::Insert, false, egui::Modifiers::SHIFT),
            ],
            ..Default::default()
        };
        <OcrApp as eframe::App>::raw_input_hook(&mut app, &ctx, &mut raw);
        assert!(
            !app.paste_requested,
            "Shift+Insert in a text field must stay with the text widget"
        );
    }

    #[test]
    fn copy_without_release_must_not_stick() {
        if cfg!(target_os = "windows") {
            let mut keys = KeyState::default();
            assert!(!keys.detect(&[egui::Event::Copy]));
            let until = keys
                .suppress_insert_until
                .expect("Copy must set the Insert-release deadline");
            assert!(until > Instant::now(), "the deadline must be in the future");
            // Simulate the deadline passing: no sleep, so the test cannot flake.
            keys.suppress_insert_until = Some(Instant::now() - Duration::from_millis(1));
            assert!(
                keys.detect(&[key_event(egui::Key::Insert, false, egui::Modifiers::SHIFT)]),
                "a Copy without a C/X release must not swallow the next Shift+Insert after the deadline"
            );
            assert!(keys.suppress_insert_until.is_none());
        }
    }

    #[test]
    fn copy_without_release_is_cleared_by_a_delivered_key_press() {
        if cfg!(target_os = "windows") {
            let mut keys = KeyState::default();
            assert!(!keys.detect(&[egui::Event::Copy]));
            assert!(keys.suppress_insert_until.is_some());
            assert!(!keys.detect(&[key_event(egui::Key::Space, true, egui::Modifiers::NONE)]));
            assert!(keys.suppress_insert_until.is_none());
            assert!(
                keys.detect(&[key_event(egui::Key::Insert, false, egui::Modifiers::SHIFT)]),
                "a delivered key press after Copy must let the next Shift+Insert paste"
            );
        }
    }

    #[test]
    fn leftover_english_backend_messages_are_not_shown_raw() {
        for error in [
            "Model files not found in C:\\x (os error 3)",
            "llama-server executable not found (device auto)",
            "PDFium not found: no PDFium library",
            "unexpected failure chain",
        ] {
            let message = friendly_failure(Lang::Ru, error);
            assert!(!message.contains("os error"), "{message}");
            assert!(
                message.chars().any(|ch| ('А'..='я').contains(&ch)),
                "message must be Russian: {message}"
            );
        }
    }
}
