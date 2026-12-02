use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use ocr_app::download::{human_bytes, verify_models, DownloadProgress, MODEL_FILES};
use ocr_app::runtime::{download_runtime, runtime_assets, verify_runtime, RuntimeProgress};
use ocr_app::{doctor, download_models, preflight, print_doctor, run_job, JobInput, JobOptions};
use ocr_app::{DEFAULT_IMAGE_MAX_TOKENS, FAST_IMAGE_MAX_TOKENS};
use ocr_core::{
    default_runtime_dir, resolve_model_dir, BlockExtraction, CoveragePass, DetailApply,
    DetailOnCpu, DetailPass, Device, FailOnQuality, LogLevel, OutputFormat, ProgressEvent,
    QualityReportMode, QualitySettings, Rotation, MODEL_ENV, RUNTIME_TAG,
};

#[derive(Parser)]
#[command(
    name = "ocr-tool",
    version,
    about = "Local OCR for PDF and images (Chandra OCR 2 via llama.cpp)",
    long_about = "Recognize Russian/English documents locally. Outputs Markdown, HTML and/or JSON.\n\
                  Requires pdfium, a llama-server build and the Chandra GGUF model; see README."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Recognize images and PDFs
    Ocr(OcrArgs),
    /// Check model, pdfium, llama-server and GPU/CPU builds
    Doctor(DoctorArgs),
    /// Model management
    Models(ModelsArgs),
    /// Runtime (llama-server + PDFium) management
    Runtime(RuntimeArgs),
    /// Launch the desktop GUI
    Gui,
}

#[derive(Args)]
struct OcrArgs {
    /// Files and/or directories (png, jpg, tiff, webp, bmp, pdf)
    #[arg(required = true)]
    inputs: Vec<PathBuf>,

    /// Output directory
    #[arg(short, long, default_value = "ocr-output")]
    output: PathBuf,

    /// Output format: md, html, json, both (md+html) or all (md+html+json)
    #[arg(long, default_value = "both", value_parser = parse_format)]
    format: OutputFormat,

    /// Extract per-block files: none, images (Image/Figure only) or all
    #[arg(long, default_value = "none", value_parser = parse_extract_blocks)]
    extract_blocks: BlockExtraction,

    /// Deprecated alias for --extract-blocks images
    #[arg(long)]
    extract_images: bool,

    /// Device selection; auto tries GPU and falls back to CPU
    #[arg(long, default_value = "auto", value_parser = parse_device)]
    device: Device,

    /// PDF rendering DPI
    #[arg(long, default_value_t = 192)]
    dpi: u32,

    /// Page orientation before OCR: auto (detect sideways scans, assumes a 90°
    /// counterclockwise correction), none (as rendered), left (rotate 90°
    /// counterclockwise), right (rotate 90° clockwise) or 180. Manual values
    /// skip detection. Aliases: ccw90 = left, cw90 = right
    #[arg(
        long,
        default_value = "auto",
        value_name = "auto|none|left|right|180",
        value_parser = parse_rotation
    )]
    rotate: Rotation,

    /// PDF page selection, 1-based (for example 1-5,7)
    #[arg(long)]
    pages: Option<String>,

    /// Password for encrypted PDFs (never written to logs or reports)
    #[arg(long)]
    password: Option<String>,

    /// Directory containing chandra-ocr-2.Q4_K_M.gguf and the mmproj
    #[arg(long)]
    model_dir: Option<PathBuf>,

    /// Directory containing llama-server (or the executable itself)
    #[arg(long)]
    llama_dir: Option<PathBuf>,

    /// PDFium library file or a directory containing it (overrides OCR_PDFIUM)
    #[arg(long)]
    pdfium: Option<PathBuf>,

    /// Recurse into subdirectories
    #[arg(long)]
    recursive: bool,

    /// Maximum decoded pixels per page/image
    #[arg(long, default_value_t = 40_000_000)]
    max_pixels: u64,

    /// Maximum generated tokens per page
    #[arg(long, default_value_t = 4096)]
    max_tokens: u32,

    /// Fast profile: 2048 image tokens instead of 4096 (~15% faster; table
    /// rows can shift). Overrides --image-max-tokens.
    #[arg(long)]
    fast: bool,

    /// Maximum vision tokens per image (advanced; 2048 = fast, 4096 = quality)
    #[arg(long)]
    image_max_tokens: Option<u32>,

    /// Recognize PDF pages in pairs (1 or 2); 2 raises throughput on GPU
    #[arg(long, default_value_t = 1)]
    parallel_pages: u32,

    /// Per-page HTTP timeout in seconds
    #[arg(long, default_value_t = 600)]
    timeout: u64,

    /// Print the final report as JSON on stdout (progress still goes to stderr)
    #[arg(long)]
    json: bool,

    /// Multi-scale detail pass: auto (only when first-pass checks need it),
    /// always (maximum validation) or off
    #[arg(
        long,
        default_value = "auto",
        value_name = "auto|always|off",
        value_parser = parse_detail_pass
    )]
    detail_pass: DetailPass,

    /// Detail-pass scales as multipliers of the base DPI (default 2,3)
    #[arg(
        long,
        default_value = "2,3",
        value_name = "2,3",
        value_delimiter = ',',
        value_parser = parse_scale
    )]
    detail_scales: Vec<u32>,

    /// Maximum extra OCR requests per page for the detail pass (0 disables)
    #[arg(long, default_value_t = 6)]
    detail_max_requests: u32,

    /// What the detail pass may replace: all, table, header or report only
    #[arg(
        long,
        default_value = "all",
        value_name = "all|table|header|report",
        value_parser = parse_detail_apply
    )]
    detail_apply: DetailApply,

    /// Validate INN/KPP and table arithmetic (on/off, default on)
    #[arg(
        long,
        default_value = "on",
        value_name = "on|off",
        value_parser = parse_on_off,
        action = clap::ArgAction::Set
    )]
    quality_checks: bool,

    /// Quality report: json (default), md, all or off
    #[arg(
        long,
        default_value = "json",
        value_name = "json|md|all|off",
        value_parser = parse_quality_report
    )]
    quality_report: QualityReportMode,

    /// Run the detail pass on CPU: skip (default) or allow
    #[arg(
        long,
        default_value = "skip",
        value_name = "skip|allow",
        value_parser = parse_detail_on_cpu
    )]
    detail_on_cpu: DetailOnCpu,

    /// Coverage/model-health/table/required-field completeness checks
    #[arg(
        long,
        default_value = "on",
        value_name = "on|off",
        value_parser = parse_on_off,
        action = clap::ArgAction::Set
    )]
    completeness: bool,

    /// Retry pages with actionable completeness issues at a higher resolution:
    /// auto (only problem pages), always (every selected page) or off
    #[arg(
        long,
        default_value = "auto",
        value_name = "auto|always|off",
        value_parser = parse_coverage_pass
    )]
    coverage_pass: CoveragePass,

    /// Write red/green page coverage PNGs
    #[arg(
        long,
        default_value = "on",
        value_name = "on|off",
        value_parser = parse_on_off,
        action = clap::ArgAction::Set
    )]
    coverage_image: bool,

    /// Exit with code 3 when quality reaches warn/fail (default off)
    #[arg(
        long,
        default_value = "off",
        value_name = "off|warn|fail",
        value_parser = parse_fail_on_quality
    )]
    fail_on_quality: FailOnQuality,
}

#[derive(Args)]
struct DoctorArgs {
    /// Model directory to inspect (overrides OCR_MODEL_DIR)
    #[arg(long)]
    model_dir: Option<PathBuf>,

    /// llama-server directory to inspect
    #[arg(long)]
    llama_dir: Option<PathBuf>,

    /// Machine-readable output
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct ModelsArgs {
    #[command(subcommand)]
    command: ModelsCommand,
}

#[derive(Subcommand)]
enum ModelsCommand {
    /// Download the pinned Q4_K_M model and mmproj from Hugging Face
    Download(DownloadArgs),
    /// Check the model directory; --deep also verifies SHA-256 (~3.4 GB read)
    Verify(VerifyArgs),
}

#[derive(Args)]
struct DownloadArgs {
    /// Destination directory (defaults to OCR_MODEL_DIR or app-data)
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Replace existing files and restart partial downloads
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct VerifyArgs {
    /// Model directory (defaults to OCR_MODEL_DIR or app-data)
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Hash the weights and compare with the pinned SHA-256
    #[arg(long)]
    deep: bool,
}

#[derive(Args)]
struct RuntimeArgs {
    #[command(subcommand)]
    command: RuntimeCommand,
}

#[derive(Subcommand)]
enum RuntimeCommand {
    /// Download llama-server (and CPU fallback) plus PDFium
    Download(RuntimeDownloadArgs),
    /// Check an installed runtime folder without using the network
    Verify(RuntimeVerifyArgs),
}

#[derive(Args)]
struct RuntimeDownloadArgs {
    /// Destination runtime folder (defaults to the app-data runtime folder)
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Replace installed components and partial downloads
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct RuntimeVerifyArgs {
    /// Runtime folder (defaults to the app-data runtime folder)
    #[arg(long)]
    dir: Option<PathBuf>,
}

fn parse_device(value: &str) -> Result<Device, String> {
    value.parse()
}

fn parse_format(value: &str) -> Result<OutputFormat, String> {
    value.parse()
}

fn parse_extract_blocks(value: &str) -> Result<BlockExtraction, String> {
    value.parse()
}

fn parse_rotation(value: &str) -> Result<Rotation, String> {
    value.parse()
}

fn parse_detail_pass(value: &str) -> Result<DetailPass, String> {
    value.parse()
}

fn parse_coverage_pass(value: &str) -> Result<CoveragePass, String> {
    value.parse()
}

fn parse_scale(value: &str) -> Result<u32, String> {
    let scale: u32 = value
        .trim()
        .parse()
        .map_err(|_| format!("invalid detail scale '{value}' (expected a number 1..=8)"))?;
    if !(1..=8).contains(&scale) {
        return Err(format!("detail scale {scale} is out of range (1..=8)"));
    }
    Ok(scale)
}

fn parse_detail_apply(value: &str) -> Result<DetailApply, String> {
    value.parse()
}

fn parse_quality_report(value: &str) -> Result<QualityReportMode, String> {
    value.parse()
}

fn parse_detail_on_cpu(value: &str) -> Result<DetailOnCpu, String> {
    value.parse()
}

fn parse_fail_on_quality(value: &str) -> Result<FailOnQuality, String> {
    value.parse()
}

fn quality_gate_failed(report: &ocr_app::JobReport, policy: FailOnQuality) -> bool {
    match policy {
        FailOnQuality::Off => false,
        FailOnQuality::Warn => report.documents.iter().any(|document| {
            document
                .quality
                .as_ref()
                .map(|quality| quality.status != ocr_core::QualityStatus::Pass)
                .unwrap_or(false)
        }),
        FailOnQuality::Fail => report.documents.iter().any(|document| {
            document
                .quality
                .as_ref()
                .map(|quality| quality.status == ocr_core::QualityStatus::Fail)
                .unwrap_or(false)
        }),
    }
}

fn parse_on_off(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" | "1" => Ok(true),
        "off" | "no" | "false" | "0" => Ok(false),
        other => Err(format!("invalid value '{other}' (expected on or off)")),
    }
}

/// `--extract-images` is the old boolean alias for `--extract-blocks images`.
fn effective_extract_blocks(alias: bool, mode: BlockExtraction) -> BlockExtraction {
    if alias {
        BlockExtraction::Images
    } else {
        mode
    }
}

/// `--fast` wins over the advanced `--image-max-tokens` value.
fn effective_image_max_tokens(fast: bool, explicit: Option<u32>) -> u32 {
    if fast {
        FAST_IMAGE_MAX_TOKENS
    } else {
        explicit.unwrap_or(DEFAULT_IMAGE_MAX_TOKENS)
    }
}

fn main() {
    let cli = Cli::parse();
    let code = match execute(cli) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("ocr-tool: error: {error:#}");
            3
        }
    };
    std::process::exit(code);
}

fn execute(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Ocr(args) => run_ocr(args),
        Command::Doctor(args) => run_doctor(args),
        Command::Models(args) => run_models(args),
        Command::Runtime(args) => run_runtime(args),
        Command::Gui => run_gui(),
    }
}

fn run_ocr(args: OcrArgs) -> Result<i32> {
    let options = JobOptions {
        inputs: args
            .inputs
            .into_iter()
            .map(|path| JobInput::new(path, args.recursive))
            .collect(),
        output_dir: args.output,
        format: args.format,
        device: args.device,
        dpi: args.dpi,
        pages: args.pages,
        password: args.password,
        model_dir: args.model_dir,
        llama_dir: args.llama_dir,
        pdfium: args.pdfium,
        max_pixels: args.max_pixels,
        max_tokens: args.max_tokens,
        rotation: args.rotate,
        image_max_tokens: effective_image_max_tokens(args.fast, args.image_max_tokens),
        parallel_pages: args.parallel_pages,
        request_timeout_secs: args.timeout,
        extract_blocks: effective_extract_blocks(args.extract_images, args.extract_blocks),
        quality: QualitySettings {
            detail_pass: args.detail_pass,
            detail_scales: args.detail_scales,
            detail_max_requests: args.detail_max_requests,
            detail_apply: args.detail_apply,
            quality_checks: args.quality_checks,
            quality_report: args.quality_report,
            detail_on_cpu: args.detail_on_cpu,
            completeness: args.completeness,
            coverage_pass: args.coverage_pass,
            coverage_image: args.coverage_image,
            fail_on_quality: args.fail_on_quality,
        },
        preloaded_server: None,
    };

    // Preflight errors are configuration/user errors -> exit 2.
    if let Err(error) = preflight(&options) {
        eprintln!("ocr-tool: configuration error: {error:#}");
        return Ok(2);
    }

    let cancel = Arc::new(AtomicBool::new(false));
    install_ctrlc(cancel.clone());

    let mut printer = ProgressPrinter::new();
    let result = run_job(&options, &cancel, &mut |event| printer.handle(event));

    match result {
        Ok(report) => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!();
                println!(
                    "Done: {}/{} document(s), {} page(s) in {:.1}s on {}",
                    report.documents_ok,
                    report.documents_ok + report.documents_failed,
                    report.pages_ok,
                    report.elapsed_ms as f64 / 1000.0,
                    report.device
                );
                if report.documents_failed > 0 || report.pages_failed > 0 {
                    println!(
                        "Errors: {} document(s), {} page(s); see above and _meta.json",
                        report.documents_failed, report.pages_failed
                    );
                }
                if report.cancelled {
                    println!("Cancelled; partial outputs were kept.");
                }
                println!("Output: {}", report.output_dir);
                for output in &report.outputs {
                    println!("  {output}");
                }
            }
            let succeeded =
                !report.cancelled && report.documents_failed == 0 && report.pages_failed == 0;
            let quality_failed = quality_gate_failed(&report, options.quality.fail_on_quality);
            if quality_failed && succeeded {
                eprintln!(
                    "ocr-tool: quality gate: {} requested and a document reached that status",
                    options.quality.fail_on_quality
                );
            }
            Ok(if succeeded && !quality_failed { 0 } else { 3 })
        }
        Err(error) => {
            eprintln!("ocr-tool: processing failed: {error:#}");
            Ok(3)
        }
    }
}

fn run_doctor(args: DoctorArgs) -> Result<i32> {
    let report = doctor(args.model_dir.as_deref(), args.llama_dir.as_deref());
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_doctor(&report);
    }
    Ok(0)
}

fn run_models(args: ModelsArgs) -> Result<i32> {
    match args.command {
        ModelsCommand::Download(download) => {
            let env_dir = std::env::var_os(MODEL_ENV);
            let dir = resolve_model_dir(download.dir.as_deref(), env_dir.as_deref());
            println!(
                "Downloading {} file(s) from {} to {}",
                MODEL_FILES.len(),
                ocr_app::download::REPO_URL,
                dir.display()
            );
            let mut printer = DownloadPrinter::default();
            match download_models(&dir, download.force, &mut |progress| {
                printer.handle(progress)
            }) {
                Ok(files) => {
                    printer.finish_line();
                    println!("Model ready:");
                    for file in files {
                        let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                        println!("  {} ({})", file.display(), human_bytes(size));
                    }
                    Ok(0)
                }
                Err(error) => {
                    printer.finish_line();
                    eprintln!("ocr-tool: model download failed: {error:#}");
                    Ok(3)
                }
            }
        }
        ModelsCommand::Verify(verify) => {
            let env_dir = std::env::var_os(MODEL_ENV);
            let dir = resolve_model_dir(verify.dir.as_deref(), env_dir.as_deref());
            match verify_models(&dir, verify.deep) {
                Ok(()) => {
                    println!(
                        "Model OK: {} ({} checked)",
                        dir.display(),
                        if verify.deep {
                            "size + SHA-256"
                        } else {
                            "size"
                        }
                    );
                    Ok(0)
                }
                Err(error) => {
                    eprintln!("ocr-tool: model verification failed: {error:#}");
                    Ok(2)
                }
            }
        }
    }
}

fn run_runtime(args: RuntimeArgs) -> Result<i32> {
    match args.command {
        RuntimeCommand::Download(download) => {
            let dir = download.dir.clone().unwrap_or_else(default_runtime_dir);
            let assets = match runtime_assets() {
                Ok(assets) => assets,
                Err(error) => {
                    eprintln!("ocr-tool: runtime download failed: {error:#}");
                    return Ok(3);
                }
            };
            let total: u64 = assets.iter().map(|asset| asset.size).sum();
            println!(
                "Downloading {} runtime component(s) (~{}) for {} to {}",
                assets.len(),
                human_bytes(total),
                RUNTIME_TAG,
                dir.display()
            );
            let cancel = AtomicBool::new(false);
            let mut printer = RuntimePrinter::default();
            match download_runtime(&dir, download.force, &cancel, &mut |progress| {
                printer.handle(progress)
            }) {
                Ok(install) => {
                    printer.finish_line();
                    println!("Runtime ready:");
                    println!("  gpu:    {}", install.llama_gpu.display());
                    println!("  cpu:    {}", install.llama_cpu.display());
                    println!("  pdfium: {}", install.pdfium.display());
                    println!(
                        "Downloaded: {} ({} new)",
                        human_bytes(total),
                        human_bytes(install.downloaded_bytes)
                    );
                    Ok(0)
                }
                Err(error) => {
                    printer.finish_line();
                    eprintln!("ocr-tool: runtime download failed: {error:#}");
                    Ok(3)
                }
            }
        }
        RuntimeCommand::Verify(verify) => {
            let dir = verify.dir.unwrap_or_else(default_runtime_dir);
            match verify_runtime(&dir) {
                Ok(install) => {
                    println!(
                        "Runtime OK: {} (gpu {}, cpu {}, pdfium {})",
                        dir.display(),
                        install.llama_gpu.display(),
                        install.llama_cpu.display(),
                        install.pdfium.display()
                    );
                    Ok(0)
                }
                Err(error) => {
                    eprintln!("ocr-tool: runtime verification failed: {error:#}");
                    Ok(2)
                }
            }
        }
    }
}

fn run_gui() -> Result<i32> {
    let current = std::env::current_exe()?;
    let dir = current
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let name = if cfg!(windows) {
        "ocr-tool-gui.exe"
    } else {
        "ocr-tool-gui"
    };
    let gui = dir.join(name);
    if !gui.is_file() {
        eprintln!(
            "ocr-tool: GUI executable not found at {}; build it with `cargo build --release -p ocr-gui`",
            gui.display()
        );
        return Ok(2);
    }
    std::process::Command::new(&gui).spawn()?;
    println!("Launched {}", gui.display());
    Ok(0)
}

fn install_ctrlc(cancel: Arc<AtomicBool>) {
    let signals = Arc::new(AtomicUsize::new(0));
    if ctrlc::set_handler(move || {
        let count = signals.fetch_add(1, Ordering::SeqCst) + 1;
        if count == 1 {
            cancel.store(true, Ordering::SeqCst);
            eprintln!("\nocr-tool: cancelling (press Ctrl+C again to force quit)...");
        } else {
            std::process::exit(130);
        }
    })
    .is_err()
    {
        eprintln!("ocr-tool: warning: could not install Ctrl+C handler");
    }
}

struct ProgressPrinter;

impl ProgressPrinter {
    fn new() -> Self {
        Self
    }

    fn handle(&mut self, event: ProgressEvent) {
        match event {
            ProgressEvent::JobStarted { files, output_dir } => {
                eprintln!("ocr-tool: {files} file(s) -> {output_dir}");
            }
            ProgressEvent::FileStarted { index, total, path } => {
                eprintln!("[{index}/{total}] {path}");
            }
            ProgressEvent::PageStarted {
                page,
                total_pages,
                selected_index,
                selected_total,
                ..
            } => {
                eprint!(
                    "{}",
                    page_progress_label(page, total_pages, selected_index, selected_total)
                );
            }
            ProgressEvent::PageFinished {
                page,
                chars,
                elapsed,
                ..
            } => {
                eprintln!(
                    "\r  page {page}: {chars} chars in {:.1}s        ",
                    elapsed.as_secs_f64()
                );
            }
            ProgressEvent::PageFailed { page, error, .. } => {
                eprintln!("\r  page {page}: FAILED: {error}");
            }
            ProgressEvent::FileFinished {
                outputs,
                pages_ok,
                pages_failed,
                elapsed,
                ..
            } => {
                eprintln!(
                    "  {pages_ok} page(s) ok, {pages_failed} failed in {:.1}s",
                    elapsed.as_secs_f64()
                );
                for output in outputs {
                    eprintln!("  -> {output}");
                }
            }
            ProgressEvent::FileFailed { error, .. } => {
                eprintln!("  FAILED: {error}");
            }
            ProgressEvent::Log { level, message } => {
                let prefix = match level {
                    LogLevel::Info => "  ",
                    LogLevel::Warning => "  warning: ",
                    LogLevel::Error => "  error: ",
                };
                eprintln!("{prefix}{message}");
            }
            ProgressEvent::JobFinished {
                documents_ok,
                documents_failed,
                elapsed,
                cancelled,
            } => {
                eprintln!(
                    "ocr-tool: finished in {:.1}s ({} ok, {} failed{})",
                    elapsed.as_secs_f64(),
                    documents_ok,
                    documents_failed,
                    if cancelled { ", cancelled" } else { "" }
                );
            }
        }
    }
}

#[derive(Default)]
struct DownloadPrinter {
    last_percent: Option<u64>,
    line_open: bool,
}

impl DownloadPrinter {
    fn handle(&mut self, progress: DownloadProgress) {
        let percent = progress
            .total
            .map(|total| (progress.downloaded.saturating_mul(100) / total.max(1)).min(100));
        if progress.done {
            self.finish_line();
            eprintln!(
                "  {}: {} ({} / {} files)",
                progress.file,
                if progress.skipped {
                    "already present"
                } else {
                    "downloaded"
                },
                progress.file_index,
                progress.file_count
            );
            self.last_percent = None;
            return;
        }
        if percent == self.last_percent {
            return;
        }
        self.last_percent = percent;
        let pct = percent
            .map(|p| format!("{p:3}%"))
            .unwrap_or_else(|| "  ?%".to_string());
        eprint!(
            "\r  [{}] {} {pct}  {}",
            progress.file_index,
            progress.file,
            human_bytes(progress.downloaded)
        );
        self.line_open = true;
        use std::io::Write;
        let _ = std::io::stderr().flush();
    }

    fn finish_line(&mut self) {
        if self.line_open {
            eprintln!();
            self.line_open = false;
        }
    }
}

#[derive(Default)]
struct RuntimePrinter {
    last_percent: Option<u64>,
    line_open: bool,
}

impl RuntimePrinter {
    fn handle(&mut self, progress: RuntimeProgress) {
        let percent = (progress.downloaded.saturating_mul(100) / progress.total.max(1)).min(100);
        if progress.done {
            self.finish_line();
            eprintln!(
                "  {}: {} ({})",
                progress.component.as_str(),
                if progress.skipped {
                    "already present"
                } else {
                    "installed"
                },
                human_bytes(progress.total)
            );
            self.last_percent = None;
            return;
        }
        if self.last_percent == Some(percent) {
            return;
        }
        self.last_percent = Some(percent);
        eprint!(
            "\r  {}: {percent:3}%  {} / {}",
            progress.component.as_str(),
            human_bytes(progress.downloaded),
            human_bytes(progress.total)
        );
        self.line_open = true;
        use std::io::Write;
        let _ = std::io::stderr().flush();
    }

    fn finish_line(&mut self) {
        if self.line_open {
            eprintln!();
            self.line_open = false;
        }
    }
}

/// `--pages 9-99` on an 11-page document must print `page 9/11`, not `9/3`.
fn page_progress_label(page: u32, total: u32, selected_index: u32, selected_total: u32) -> String {
    if selected_total != total {
        format!(
            "  page {page}/{total} (selected {selected_index}/{selected_total}): recognizing..."
        )
    } else {
        format!("  page {page}/{total}: recognizing...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_progress_shows_document_page_and_selected_index() {
        assert_eq!(
            page_progress_label(9, 11, 1, 3),
            "  page 9/11 (selected 1/3): recognizing..."
        );
        assert_eq!(
            page_progress_label(1, 2, 1, 2),
            "  page 1/2: recognizing..."
        );
    }

    #[test]
    fn block_extraction_flags_parse_and_alias_wins() {
        let cli =
            Cli::try_parse_from(["ocr-tool", "ocr", "a.png", "--extract-blocks", "all"]).unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert_eq!(args.extract_blocks, BlockExtraction::All);
                assert!(!args.extract_images);
            }
            _ => panic!("expected ocr"),
        }

        let cli = Cli::try_parse_from(["ocr-tool", "ocr", "a.png", "--extract-images"]).unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert_eq!(args.extract_blocks, BlockExtraction::None);
                assert!(args.extract_images);
                assert_eq!(
                    effective_extract_blocks(args.extract_images, args.extract_blocks),
                    BlockExtraction::Images
                );
            }
            _ => panic!("expected ocr"),
        }
    }

    #[test]
    fn quality_flags_default_to_the_owner_decision() {
        let cli = Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf"]).unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert_eq!(args.detail_pass, DetailPass::Auto);
                assert_eq!(args.detail_scales, vec![2, 3]);
                assert_eq!(args.detail_max_requests, 6);
                assert_eq!(args.detail_apply, DetailApply::All);
                assert!(args.quality_checks);
                assert_eq!(args.quality_report, QualityReportMode::Json);
                assert_eq!(args.detail_on_cpu, DetailOnCpu::Skip);
                assert!(args.completeness);
                assert!(args.coverage_image);
                assert_eq!(args.fail_on_quality, FailOnQuality::Off);
            }
            _ => panic!("expected ocr"),
        }
    }

    #[test]
    fn completeness_flags_parse_and_disable() {
        let cli = Cli::try_parse_from([
            "ocr-tool",
            "ocr",
            "a.pdf",
            "--completeness",
            "off",
            "--coverage-image",
            "off",
            "--fail-on-quality",
            "warn",
        ])
        .unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert!(!args.completeness);
                assert!(!args.coverage_image);
                assert_eq!(args.fail_on_quality, FailOnQuality::Warn);
            }
            _ => panic!("expected ocr"),
        }
        assert!(
            Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf", "--fail-on-quality", "strict"])
                .is_err()
        );
    }

    #[test]
    fn quality_flags_accept_every_documented_value() {
        let cli = Cli::try_parse_from([
            "ocr-tool",
            "ocr",
            "a.pdf",
            "--detail-pass",
            "always",
            "--detail-scales",
            "2,4",
            "--detail-max-requests",
            "3",
            "--detail-apply",
            "header",
            "--quality-checks",
            "off",
            "--quality-report",
            "all",
            "--detail-on-cpu",
            "allow",
            "--coverage-pass",
            "always",
        ])
        .unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert_eq!(args.detail_pass, DetailPass::Always);
                assert_eq!(args.detail_scales, vec![2, 4]);
                assert_eq!(args.detail_max_requests, 3);
                assert_eq!(args.detail_apply, DetailApply::Header);
                assert!(!args.quality_checks);
                assert_eq!(args.quality_report, QualityReportMode::All);
                assert_eq!(args.detail_on_cpu, DetailOnCpu::Allow);
                assert_eq!(args.coverage_pass, CoveragePass::Always);
            }
            _ => panic!("expected ocr"),
        }
    }

    #[test]
    fn quality_flags_reject_bad_values() {
        for args in [
            vec!["--detail-pass", "sometimes"],
            vec!["--detail-scales", "2,9"],
            vec!["--detail-scales", ""],
            vec!["--detail-apply", "nothing"],
            vec!["--quality-checks", "maybe"],
            vec!["--quality-report", "pdf"],
            vec!["--detail-on-cpu", "always"],
            vec!["--coverage-pass", "sometimes"],
        ] {
            let mut argv = vec!["ocr-tool", "ocr", "a.pdf"];
            argv.extend(args.iter().copied());
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "expected a parse error for {args:?}"
            );
        }
    }

    #[test]
    fn quality_settings_are_plumbed_into_job_options() {
        let cli = Cli::try_parse_from([
            "ocr-tool",
            "ocr",
            "a.pdf",
            "--detail-pass",
            "off",
            "--quality-report",
            "md",
            "--detail-scales",
            "1",
        ])
        .unwrap();
        match cli.command {
            Command::Ocr(args) => {
                let settings = QualitySettings {
                    detail_pass: args.detail_pass,
                    detail_scales: args.detail_scales.clone(),
                    detail_max_requests: args.detail_max_requests,
                    detail_apply: args.detail_apply,
                    quality_checks: args.quality_checks,
                    quality_report: args.quality_report,
                    detail_on_cpu: args.detail_on_cpu,
                    completeness: args.completeness,
                    coverage_pass: args.coverage_pass,
                    coverage_image: args.coverage_image,
                    fail_on_quality: args.fail_on_quality,
                };
                assert_eq!(settings.detail_pass, DetailPass::Off);
                assert_eq!(settings.quality_report, QualityReportMode::Md);
                assert_eq!(settings.coverage_pass, CoveragePass::Auto);
                assert_eq!(settings.extra_scales(), Vec::<u32>::new());
                assert!(settings.validate().is_ok());
            }
            _ => panic!("expected ocr"),
        }
    }

    #[test]
    fn rotation_flag_defaults_to_auto_and_parses_directions() {
        let cli = Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf"]).unwrap();
        match cli.command {
            Command::Ocr(args) => assert_eq!(args.rotate, Rotation::Auto),
            _ => panic!("expected ocr"),
        }

        for (value, expected) in [
            ("auto", Rotation::Auto),
            ("none", Rotation::None),
            ("left", Rotation::Ccw90),
            ("right", Rotation::Cw90),
            ("180", Rotation::Half),
            ("ccw90", Rotation::Ccw90),
            ("cw90", Rotation::Cw90),
        ] {
            let cli = Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf", "--rotate", value])
                .unwrap_or_else(|error| panic!("--rotate {value}: {error}"));
            match cli.command {
                Command::Ocr(args) => assert_eq!(args.rotate, expected, "--rotate {value}"),
                _ => panic!("expected ocr"),
            }
        }

        assert!(Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf", "--rotate", "sideways"]).is_err());
    }

    #[test]
    fn fast_profile_maps_to_2048_and_overrides_explicit_tokens() {
        let cli = Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf", "--fast"]).unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert!(args.fast);
                assert_eq!(
                    effective_image_max_tokens(args.fast, args.image_max_tokens),
                    FAST_IMAGE_MAX_TOKENS
                );
            }
            _ => panic!("expected ocr"),
        }

        let cli = Cli::try_parse_from([
            "ocr-tool",
            "ocr",
            "a.pdf",
            "--fast",
            "--image-max-tokens",
            "4096",
        ])
        .unwrap();
        match cli.command {
            Command::Ocr(args) => assert_eq!(
                effective_image_max_tokens(args.fast, args.image_max_tokens),
                FAST_IMAGE_MAX_TOKENS,
                "--fast must win over an explicit token count"
            ),
            _ => panic!("expected ocr"),
        }
    }

    #[test]
    fn quality_is_the_default_and_advanced_tokens_are_honored() {
        let cli = Cli::try_parse_from(["ocr-tool", "ocr", "a.pdf"]).unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert!(!args.fast);
                assert_eq!(args.parallel_pages, 1);
                assert_eq!(
                    effective_image_max_tokens(args.fast, args.image_max_tokens),
                    DEFAULT_IMAGE_MAX_TOKENS
                );
            }
            _ => panic!("expected ocr"),
        }

        let cli = Cli::try_parse_from([
            "ocr-tool",
            "ocr",
            "a.pdf",
            "--image-max-tokens",
            "2048",
            "--parallel-pages",
            "2",
        ])
        .unwrap();
        match cli.command {
            Command::Ocr(args) => {
                assert_eq!(
                    effective_image_max_tokens(args.fast, args.image_max_tokens),
                    2048
                );
                assert_eq!(args.parallel_pages, 2);
            }
            _ => panic!("expected ocr"),
        }
    }
}
