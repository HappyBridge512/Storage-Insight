#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::{App, CreationContext, Frame, NativeOptions};
use egui::{CentralPanel, Color32, Context, RichText, SidePanel, TopBottomPanel, Ui, Visuals};
use egui_plot::{Line, Plot, PlotPoints};
use si_alerts::{PerformanceAlertThresholds, PerformanceAlertTracker};
use si_core::models::{DiskPerformanceSample, DriveHealthReport, HealthStatus, PhysicalDrive};
use si_core::{config::Theme, events::NavigationPage, reports::ReportFormat, AppConfig};
use si_scanner::{
    classify_extension, find_duplicates_with_io_threads, scan_with_progress, DuplicateFile,
    DuplicateScanProgress, DuplicateScanResult, ScanEntry, ScanProgress, ScanSummary,
};
use si_storage::{AlertEventInput, AlertHistoryRecord, Database, ScanUpdate};
use si_windows::discover_physical_disks;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

fn main() -> anyhow::Result<()> {
    let app_directory = app_data_dir();
    let _log_guard = initialize_tracing(&app_directory)?;
    let _log_retention = start_log_retention_worker(app_directory.clone());
    let config = load_config();
    let database_path = database_path();
    let database = match Database::open(&database_path) {
        Ok(database) => database,
        Err(error) => {
            tracing::error!(%error, "database initialization failed");
            si_windows::show_startup_error(&format!(
                "Storage Insight could not initialize its database:\n\n{error}"
            ));
            return Ok(());
        }
    };
    tracing::info!(database = %database.path().display(), "database initialized");
    match database.integrity_check() {
        Ok(value) if value == "ok" => tracing::info!("integrity_check=ok"),
        Ok(value) => {
            tracing::error!(integrity_result = %value, "database integrity check failed");
            si_windows::show_startup_error(&format!(
                "Storage Insight detected a SQLite integrity problem:\n\n{value}"
            ));
            return Ok(());
        }
        Err(error) => {
            tracing::error!(%error, "database integrity check failed");
            si_windows::show_startup_error(&format!(
                "Storage Insight could not verify its database:\n\n{error}"
            ));
            return Ok(());
        }
    }
    let physical_disks = discover_physical_disks();
    let physical_volume_count = physical_disks
        .iter()
        .map(|disk| disk.volumes.len())
        .sum::<usize>();
    tracing::info!(
        physical_disks = physical_disks.len(),
        mapped_volumes = physical_volume_count,
        "Windows disk discovery completed"
    );

    let app_icon = Arc::new(application_icon_data());
    let options = NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([960.0, 600.0])
            .with_title("Storage Insight 2.0")
            .with_icon(app_icon),
        ..Default::default()
    };

    eframe::run_native(
        "Storage Insight 2.0",
        options,
        Box::new(move |cc| {
            Ok(Box::new(StorageInsightApp::new(
                cc,
                config,
                database_path,
                physical_disks,
                database,
            )))
        }),
    )
    .map_err(|error| anyhow::anyhow!("failed to launch application: {error}"))?;
    Ok(())
}

struct LargestFilesCache {
    search: String,
    entries: Vec<ScanEntry>,
}

struct TreemapCache {
    current_directory: PathBuf,
    category: String,
    search: String,
    items: Vec<TreemapItem>,
}

fn initialize_tracing(
    app_directory: &Path,
) -> anyhow::Result<tracing_appender::non_blocking::WorkerGuard> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    std::fs::create_dir_all(app_directory)?;
    if let Err(error) = prune_old_log_files(app_directory) {
        eprintln!("Could not prune old Storage Insight logs: {error}");
    }
    let file_appender = tracing_appender::rolling::daily(app_directory, "storage-insight.log");
    let (file_writer, log_guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(fmt::layer().with_writer(file_writer))
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to initialize tracing: {error}"))?;
    Ok(log_guard)
}

fn prune_old_log_files(directory: &Path) -> std::io::Result<()> {
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(14 * 24 * 60 * 60);
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("storage-insight.log."))
        {
            continue;
        }
        if entry.metadata()?.modified()? < cutoff {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

struct LogRetentionWorker {
    stop_sender: mpsc::SyncSender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for LogRetentionWorker {
    fn drop(&mut self) {
        if self.stop_sender.send(()).is_err() {
            tracing::warn!("log retention worker stopped before shutdown");
        }
        if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            tracing::error!("log retention worker panicked during shutdown");
        }
    }
}

fn start_log_retention_worker(directory: PathBuf) -> LogRetentionWorker {
    let (stop_sender, stop_receiver) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || loop {
        match stop_receiver.recv_timeout(Duration::from_secs(24 * 60 * 60)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Err(error) = prune_old_log_files(&directory) {
                    tracing::warn!(%error, "failed to prune old log files");
                }
            }
        }
    });
    LogRetentionWorker {
        stop_sender,
        worker: Some(worker),
    }
}

fn app_data_dir() -> PathBuf {
    if let Some(app_data) = std::env::var_os("APPDATA") {
        PathBuf::from(app_data).join("Storage Insight")
    } else {
        std::env::temp_dir().join("Storage Insight")
    }
}

fn application_icon_data() -> egui::IconData {
    let mut rgba = vec![0_u8; 32 * 32 * 4];
    for y in 0usize..32 {
        for x in 0usize..32 {
            let dx = if x < 6 { 6 - x } else { x.saturating_sub(25) };
            let dy = if y < 6 { 6 - y } else { y.saturating_sub(25) };
            if dx * dx + dy * dy <= 36 {
                let offset = (y * 32 + x) * 4;
                rgba[offset..offset + 4].copy_from_slice(&[15, 23, 42, 255]);
            }
        }
    }

    for y in 7..25 {
        for x in 7..25 {
            let offset = (y * 32 + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&[42, 119, 205, 255]);
        }
    }
    for y in 10..23 {
        for x in [10, 16, 22] {
            let offset = (y * 32 + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&[235, 242, 250, 255]);
        }
    }
    for x in 10..23 {
        let offset = (23 * 32 + x) * 4;
        rgba[offset..offset + 4].copy_from_slice(&[235, 242, 250, 255]);
    }

    egui::IconData {
        rgba,
        width: 32,
        height: 32,
    }
}

fn database_path() -> PathBuf {
    app_data_dir().join("storage-insight.db")
}

fn config_path() -> PathBuf {
    app_data_dir().join("config.toml")
}

fn load_config() -> AppConfig {
    let path = config_path();
    match fs::read_to_string(&path) {
        Ok(input) => match AppConfig::from_toml(&input) {
            Ok(config) => match config.validate() {
                Ok(()) => config,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "configuration validation failed; using defaults");
                    AppConfig::default()
                }
            },
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "invalid configuration; using defaults");
                AppConfig::default()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => AppConfig::default(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "configuration unavailable; using defaults");
            AppConfig::default()
        }
    }
}

fn save_config(config: &AppConfig) -> anyhow::Result<()> {
    config
        .validate()
        .map_err(|error| anyhow::anyhow!("invalid settings: {error}"))?;
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_config_atomically(&path, config.toml()?.as_bytes())?;
    Ok(())
}

fn write_config_atomically(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;

    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("configuration path has no file name"))?
        .to_string_lossy();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let temporary = path.with_file_name(format!("{file_name}.tmp-{}-{nonce}", std::process::id()));

    let result = (|| -> anyhow::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();

    if let Err(error) = result {
        if temporary.exists() {
            if let Err(cleanup_error) = fs::remove_file(&temporary) {
                tracing::warn!(
                    path = %temporary.display(),
                    %cleanup_error,
                    "failed to remove temporary configuration file"
                );
            }
        }
        return Err(error);
    }
    Ok(())
}

struct StorageInsightApp {
    active_page: NavigationPage,
    config: AppConfig,
    database_path: PathBuf,
    database: Database,
    status_message: String,
    physical_disks: Vec<PhysicalDrive>,
    selected_disk: Option<String>,
    analyzer: AnalyzerState,
    duplicates: DuplicateState,
    alerts: AlertsUiState,
    exports: ExportState,
    health_reports: Vec<DriveHealthReport>,
    health_receiver: Option<mpsc::Receiver<Vec<DriveHealthReport>>>,
    selected_health_drive: Option<String>,
    health_history: Vec<si_storage::HealthHistoryRecord>,
    last_health_collection: Instant,
    performance: PerformanceState,
    #[cfg(windows)]
    tray: Option<si_windows::TrayController>,
    force_exit: bool,
    saved_auto_start: bool,
}

struct PerformanceState {
    live_samples: HashMap<String, DiskPerformanceSample>,
    worker_receiver: mpsc::Receiver<PerformanceWorkerMessage>,
    refresh_sender: mpsc::SyncSender<()>,
    database_sender: mpsc::SyncSender<PerformanceDbCommand>,
    history_receiver: mpsc::Receiver<PerformanceHistoryResult>,
    history: Vec<DiskPerformanceSample>,
    selected_disk: Option<String>,
    range: PerformanceRange,
    history_key: Option<(String, PerformanceRange)>,
    history_error: Option<String>,
    graph_paused: bool,
    stop: Arc<AtomicBool>,
    interval_ms: Arc<AtomicU64>,
    retention_days: Arc<AtomicU64>,
    monitoring_enabled: Arc<AtomicBool>,
    sampler_thread: Option<thread::JoinHandle<()>>,
    database_thread: Option<thread::JoinHandle<()>>,
}

struct AlertsUiState {
    history: Vec<AlertHistoryRecord>,
    severity_filter: String,
    device_filter: String,
    critical_count: u64,
    unread_count: u64,
    last_refresh: Instant,
    last_retention_cleanup: Instant,
    last_performance_event_update: HashMap<String, Instant>,
    performance_tracker: PerformanceAlertTracker,
    error: Option<String>,
}

struct ExportState {
    kind: ExportKind,
    format: ReportFormat,
    period: ReportPeriod,
    worker_receiver: Option<mpsc::Receiver<Result<String, String>>>,
    message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportKind {
    DiskInventory,
    AnalyzerResults,
    DuplicateGroups,
    DriveHealth,
    PerformanceHistory,
    AlertsHistory,
}

impl ExportKind {
    fn label(self) -> &'static str {
        match self {
            Self::DiskInventory => "Disk inventory",
            Self::AnalyzerResults => "Storage Analyzer results",
            Self::DuplicateGroups => "Duplicate groups",
            Self::DriveHealth => "Drive Health snapshots",
            Self::PerformanceHistory => "Performance history",
            Self::AlertsHistory => "Alerts history",
        }
    }

    fn file_stem(self) -> &'static str {
        match self {
            Self::DiskInventory => "disk-inventory",
            Self::AnalyzerResults => "storage-analysis",
            Self::DuplicateGroups => "duplicate-groups",
            Self::DriveHealth => "drive-health",
            Self::PerformanceHistory => "performance-history",
            Self::AlertsHistory => "alerts-history",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportPeriod {
    Day,
    Week,
    Month,
    All,
}

impl ReportPeriod {
    fn label(self) -> &'static str {
        match self {
            Self::Day => "24 hours",
            Self::Week => "7 days",
            Self::Month => "30 days",
            Self::All => "All retained",
        }
    }

    fn since(self) -> chrono::DateTime<chrono::Utc> {
        let now = chrono::Utc::now();
        match self {
            Self::Day => now - chrono::Duration::days(1),
            Self::Week => now - chrono::Duration::days(7),
            Self::Month => now - chrono::Duration::days(30),
            Self::All => chrono::DateTime::from_timestamp(0, 0).unwrap_or(now),
        }
    }
}

struct ExportSnapshot {
    kind: ExportKind,
    format: ReportFormat,
    period: ReportPeriod,
    disks: Vec<PhysicalDrive>,
    analyzer: Option<Arc<ScanSummary>>,
    duplicates: Option<Arc<DuplicateScanResult>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PerformanceRange {
    FiveMinutes,
    OneHour,
    OneDay,
}

impl PerformanceRange {
    fn seconds(self) -> i64 {
        match self {
            Self::FiveMinutes => 5 * 60,
            Self::OneHour => 60 * 60,
            Self::OneDay => 24 * 60 * 60,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5 minutes",
            Self::OneHour => "1 hour",
            Self::OneDay => "24 hours",
        }
    }
}

enum PerformanceWorkerMessage {
    Samples(Vec<DiskPerformanceSample>),
    Devices(Vec<PhysicalDrive>),
}

enum PerformanceDbCommand {
    Save(Vec<DiskPerformanceSample>),
    Load {
        disk_id: String,
        range: PerformanceRange,
    },
}

struct PerformanceHistoryResult {
    disk_id: String,
    range: PerformanceRange,
    result: Result<Vec<DiskPerformanceSample>, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnalyzerView {
    Treemap,
    LargestFiles,
    LargestFolders,
    FileTypes,
    History,
}

struct DriveHealthUi<'a> {
    reports: &'a [DriveHealthReport],
    selected_drive: &'a mut Option<String>,
    history: &'a mut Vec<si_storage::HealthHistoryRecord>,
    database: &'a Database,
    receiver: &'a mut Option<mpsc::Receiver<Vec<DriveHealthReport>>>,
    warning_temperature: u8,
    critical_temperature: u8,
}

struct AnalyzerState {
    root_input: String,
    scan_id: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
    thread_rx: Option<mpsc::Receiver<AnalyzerThreadMessage>>,
    worker_thread: Option<thread::JoinHandle<()>>,
    progress: Option<ScanProgress>,
    summary: Option<Arc<ScanSummary>>,
    error: Option<String>,
    treemap_cache: Option<TreemapCache>,
    largest_files_cache: Option<LargestFilesCache>,
    current_directory: Option<PathBuf>,
    selected_path: Option<PathBuf>,
    search: String,
    category: String,
    view: AnalyzerView,
    history: Vec<si_storage::ScanHistoryRecord>,
}

struct DuplicateState {
    root_input: String,
    roots: Vec<PathBuf>,
    progress: Option<DuplicateScanProgress>,
    result: Option<Arc<DuplicateScanResult>>,
    progress_receiver: Option<mpsc::Receiver<DuplicateScanProgress>>,
    worker_receiver: Option<mpsc::Receiver<Result<DuplicateScanResult, String>>>,
    worker_thread: Option<thread::JoinHandle<()>>,
    cancel: Option<Arc<AtomicBool>>,
    selected_paths: HashSet<PathBuf>,
    confirmation: Option<Vec<RecycleRequest>>,
    recycle_receiver: Option<mpsc::Receiver<RecycleResult>>,
    recycle_thread: Option<thread::JoinHandle<()>>,
    recycle_running: bool,
    message: Option<String>,
    sort: DuplicateSort,
}

#[derive(Clone)]
struct RecycleRequest {
    target: DuplicateFile,
    retained: Vec<DuplicateFile>,
}

struct RecycleResult {
    moved: Vec<PathBuf>,
    errors: Vec<(PathBuf, String)>,
}

enum AnalyzerThreadMessage {
    Progress(ScanProgress),
    Complete(Result<ScanSummary, String>),
}

impl StorageInsightApp {
    fn new(
        _cc: &CreationContext<'_>,
        config: AppConfig,
        database_path: PathBuf,
        physical_disks: Vec<PhysicalDrive>,
        database: Database,
    ) -> Self {
        let (history, history_error) = match database.list_scans() {
            Ok(history) => (history, None),
            Err(error) => {
                tracing::error!(%error, "failed to load scan history");
                (
                    Vec::new(),
                    Some(format!("Could not load scan history: {error}")),
                )
            }
        };
        let (health_tx, health_receiver) = mpsc::sync_channel(1);
        let disks_for_health = physical_disks.clone();
        let warning_temperature = f32::from(config.temperature_warning_celsius);
        let critical_temperature = f32::from(config.temperature_critical_celsius);
        thread::spawn(move || {
            let reports = disks_for_health
                .iter()
                .map(|drive| {
                    si_windows::collect_drive_health_with_thresholds(
                        drive,
                        warning_temperature,
                        critical_temperature,
                    )
                })
                .collect::<Vec<_>>();
            let _ = health_tx.send(reports);
        });
        let performance = PerformanceState::new(
            database_path.clone(),
            config.monitoring_interval_ms,
            config.performance_history_retention_days,
            physical_disks.clone(),
        );
        let alerts = AlertsUiState::new(&database, config.alert_history_retention_days);
        #[cfg(windows)]
        let icon = application_icon_data();
        let tray = match si_windows::TrayController::new(icon.rgba, icon.width, icon.height) {
            Ok(tray) => Some(tray),
            Err(error) => {
                tracing::error!(%error, "system tray initialization failed");
                None
            }
        };
        let saved_auto_start = config.auto_start_with_windows;
        let mut app = Self {
            active_page: NavigationPage::Dashboard,
            config,
            database_path,
            database,
            status_message: "System ready".to_owned(),
            physical_disks,
            selected_disk: None,
            analyzer: AnalyzerState {
                root_input: "C:\\".to_owned(),
                scan_id: None,
                cancel: None,
                thread_rx: None,
                worker_thread: None,
                progress: None,
                summary: None,
                error: history_error,
                treemap_cache: None,
                largest_files_cache: None,
                current_directory: None,
                selected_path: None,
                search: String::new(),
                category: "All".to_owned(),
                view: AnalyzerView::Treemap,
                history,
            },
            duplicates: DuplicateState {
                root_input: String::new(),
                roots: Vec::new(),
                progress: None,
                result: None,
                progress_receiver: None,
                worker_receiver: None,
                worker_thread: None,
                cancel: None,
                selected_paths: HashSet::new(),
                confirmation: None,
                recycle_receiver: None,
                recycle_thread: None,
                recycle_running: false,
                message: None,
                sort: DuplicateSort::Size,
            },
            alerts,
            exports: ExportState {
                kind: ExportKind::DiskInventory,
                format: ReportFormat::Csv,
                period: ReportPeriod::Month,
                worker_receiver: None,
                message: None,
            },
            health_reports: Vec::new(),
            health_receiver: Some(health_receiver),
            selected_health_drive: None,
            health_history: Vec::new(),
            last_health_collection: Instant::now(),
            performance,
            #[cfg(windows)]
            tray,
            force_exit: false,
            saved_auto_start,
        };
        app.apply_theme();
        app
    }

    fn apply_theme(&mut self) {
        self.status_message = "Theme updated".to_owned();
    }
}

impl PerformanceState {
    fn new(
        database_path: PathBuf,
        interval_ms: u64,
        retention_days: u32,
        initial_disks: Vec<PhysicalDrive>,
    ) -> Self {
        let (worker_sender, worker_receiver) = mpsc::sync_channel(8);
        let (refresh_sender, refresh_receiver) = mpsc::sync_channel(1);
        let (database_sender, database_receiver) = mpsc::sync_channel(8);
        let (history_sender, history_receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let interval_ms = Arc::new(AtomicU64::new(interval_ms.max(500)));
        let retention_days = Arc::new(AtomicU64::new(u64::from(retention_days.max(1))));
        let monitoring_enabled = Arc::new(AtomicBool::new(true));

        let db_stop = Arc::clone(&stop);
        let db_retention = Arc::clone(&retention_days);
        let database_thread = thread::spawn(move || {
            run_performance_database_worker(
                database_path,
                database_receiver,
                history_sender,
                db_stop,
                db_retention,
            );
        });

        let sampler_stop = Arc::clone(&stop);
        let sampler_interval = Arc::clone(&interval_ms);
        let sampler_monitoring_enabled = Arc::clone(&monitoring_enabled);
        let persistence_sender = database_sender.clone();
        let sampler_thread = thread::spawn(move || {
            run_performance_sampler(
                initial_disks,
                worker_sender,
                refresh_receiver,
                persistence_sender,
                sampler_stop,
                sampler_interval,
                sampler_monitoring_enabled,
            );
        });

        Self {
            live_samples: HashMap::new(),
            worker_receiver,
            refresh_sender,
            database_sender,
            history_receiver,
            history: Vec::new(),
            selected_disk: None,
            range: PerformanceRange::OneHour,
            history_key: None,
            history_error: None,
            graph_paused: false,
            stop,
            interval_ms,
            retention_days,
            monitoring_enabled,
            sampler_thread: Some(sampler_thread),
            database_thread: Some(database_thread),
        }
    }

    fn is_monitoring_enabled(&self) -> bool {
        self.monitoring_enabled.load(Ordering::Relaxed)
    }

    fn set_monitoring_enabled(&mut self, enabled: bool) {
        self.monitoring_enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.live_samples.clear();
        }
    }

    fn poll(&mut self, disks: &mut Vec<PhysicalDrive>) -> Vec<DiskPerformanceSample> {
        let mut observed_samples = Vec::new();
        while let Ok(message) = self.worker_receiver.try_recv() {
            match message {
                PerformanceWorkerMessage::Samples(samples) => {
                    for sample in samples {
                        observed_samples.push(sample.clone());
                        if !self.graph_paused
                            && self.selected_disk.as_deref() == Some(sample.disk_id.as_str())
                        {
                            self.history.push(sample.clone());
                        }
                        self.live_samples.insert(sample.disk_id.clone(), sample);
                    }
                    self.prune_live_history();
                }
                PerformanceWorkerMessage::Devices(refreshed) => {
                    *disks = refreshed;
                    if self
                        .selected_disk
                        .as_ref()
                        .is_some_and(|selected| !disks.iter().any(|disk| &disk.id == selected))
                    {
                        self.selected_disk = None;
                        self.history.clear();
                        self.history_key = None;
                    }
                    self.live_samples
                        .retain(|disk_id, _| disks.iter().any(|disk| &disk.id == disk_id));
                }
            }
        }

        while let Ok(result) = self.history_receiver.try_recv() {
            let result_key = (result.disk_id.clone(), result.range);
            if self.history_key.as_ref() != Some(&result_key) {
                continue;
            }
            match result.result {
                Ok(history) => {
                    self.history = history;
                    self.history_error = None;
                }
                Err(error) => {
                    self.history_error = Some(error);
                }
            }
        }
        observed_samples
    }

    fn request_history(&mut self, disk_id: &str) {
        let key = (disk_id.to_owned(), self.range);
        if self.history_key.as_ref() == Some(&key) {
            return;
        }
        match self.database_sender.try_send(PerformanceDbCommand::Load {
            disk_id: disk_id.to_owned(),
            range: self.range,
        }) {
            Ok(()) => {
                self.history_key = Some(key);
                self.history.clear();
                self.history_error = None;
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.history_error = Some("History query queue is busy; retrying.".to_owned());
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.history_error = Some("Performance history worker stopped.".to_owned());
            }
        }
    }

    fn prune_live_history(&mut self) {
        let Some(latest) = self.history.last().map(|sample| sample.sampled_at) else {
            return;
        };
        let cutoff = latest - chrono::Duration::seconds(self.range.seconds());
        self.history.retain(|sample| sample.sampled_at >= cutoff);
        if self.history.len() > 10_000 {
            let excess = self.history.len() - 10_000;
            self.history.drain(0..excess);
        }
    }
}

impl AlertsUiState {
    fn new(database: &Database, retention_days: u32) -> Self {
        let mut state = Self {
            history: Vec::new(),
            severity_filter: "All".to_owned(),
            device_filter: "All".to_owned(),
            critical_count: 0,
            unread_count: 0,
            last_refresh: Instant::now(),
            last_retention_cleanup: Instant::now(),
            last_performance_event_update: HashMap::new(),
            performance_tracker: PerformanceAlertTracker::default(),
            error: None,
        };
        if let Err(error) = database.delete_old_alert_events(retention_days) {
            tracing::error!(%error, "failed to apply initial alert retention");
        }
        state.refresh(database, true);
        state
    }

    fn refresh(&mut self, database: &Database, force: bool) {
        if force || self.last_refresh.elapsed() >= Duration::from_secs(5) {
            match database.list_alert_events(1_000) {
                Ok(history) => self.history = history,
                Err(error) => {
                    self.error = Some(format!("Could not load alert history: {error}"));
                    tracing::error!(%error, "failed to load alert history");
                }
            }
            match database.alert_counts() {
                Ok((critical, unread)) => {
                    self.critical_count = critical;
                    self.unread_count = unread;
                }
                Err(error) => {
                    self.error = Some(format!("Could not count alerts: {error}"));
                    tracing::error!(%error, "failed to count alerts");
                }
            }
            self.last_refresh = Instant::now();
        }
    }

    fn process_performance_samples(
        &mut self,
        database: &Database,
        config: &AppConfig,
        samples: &[DiskPerformanceSample],
    ) {
        let thresholds = PerformanceAlertThresholds {
            high_activity_percent: config.high_activity_threshold_percent,
            high_activity_duration_seconds: config.high_activity_duration_seconds,
            response_time_ms: config.response_time_threshold_ms,
            response_time_duration_seconds: config.response_time_duration_seconds,
            performance_alerts_enabled: config.enable_performance_alerts,
            monitoring_error_alerts_enabled: config.enable_monitoring_error_alerts,
        };
        for sample in samples {
            let evaluation = self.performance_tracker.evaluate(sample, thresholds);
            for finding in evaluation.findings {
                let condition_key = format!("{}:{}", sample.disk_id, finding.condition);
                let should_update = self
                    .last_performance_event_update
                    .get(&condition_key)
                    .map_or(true, |last| last.elapsed() >= Duration::from_secs(60));
                if should_update {
                    let metric_value = match finding.condition.as_str() {
                        "sustained-high-activity" => sample
                            .active_time_percent
                            .map(|value| format!("{value:.1}%")),
                        "sustained-high-response-time" => sample
                            .average_response_time_ms
                            .map(|value| format!("{value:.2} ms")),
                        _ => sample.error.clone(),
                    };
                    let alert = AlertEventInput {
                        condition_key: condition_key.clone(),
                        severity: finding.severity.to_owned(),
                        category: "Performance".to_owned(),
                        device_id: Some(sample.disk_id.clone()),
                        explanation: finding.explanation,
                        source: finding.source,
                        metric_value,
                    };
                    match database.upsert_alert_event(&alert) {
                        Ok(is_new) => {
                            if is_new {
                                tracing::warn!(
                                    device = %sample.disk_id,
                                    condition = %condition_key,
                                    "new disk performance alert"
                                );
                            }
                            self.last_performance_event_update
                                .insert(condition_key, Instant::now());
                        }
                        Err(error) => {
                            self.error = Some(format!("Could not persist alert: {error}"));
                            tracing::error!(%error, "failed to persist performance alert");
                        }
                    }
                }
            }
            for condition in evaluation.cleared_conditions {
                let key = format!("{}:{condition}", sample.disk_id);
                if let Err(error) = database.resolve_alert_event(&key) {
                    tracing::error!(%error, condition = %key, "failed to resolve performance alert");
                }
                self.last_performance_event_update.remove(&key);
            }
        }
    }

    fn record_device_loss(&mut self, database: &Database, disk_id: &str) {
        let condition_key = format!("{disk_id}:device-disconnected");
        let alert = AlertEventInput {
            condition_key,
            severity: "warning".to_owned(),
            category: "Monitoring".to_owned(),
            device_id: Some(disk_id.to_owned()),
            explanation: "A previously monitored physical disk is no longer available.".to_owned(),
            source: "Windows storage device refresh".to_owned(),
            metric_value: None,
        };
        if let Err(error) = database.upsert_alert_event(&alert) {
            self.error = Some(format!("Could not persist device alert: {error}"));
            tracing::error!(%error, "failed to persist device-disconnect alert");
        }
    }

    fn cleanup(&mut self, database: &Database, retention_days: u32) {
        if self.last_retention_cleanup.elapsed() >= Duration::from_secs(24 * 60 * 60) {
            if let Err(error) = database.delete_old_alert_events(retention_days) {
                tracing::error!(%error, "failed to apply alert retention");
            }
            self.last_retention_cleanup = Instant::now();
        }
    }
}

fn run_performance_sampler(
    mut disks: Vec<PhysicalDrive>,
    worker_sender: mpsc::SyncSender<PerformanceWorkerMessage>,
    refresh_receiver: mpsc::Receiver<()>,
    database_sender: mpsc::SyncSender<PerformanceDbCommand>,
    stop: Arc<AtomicBool>,
    interval_ms: Arc<AtomicU64>,
    monitoring_enabled: Arc<AtomicBool>,
) {
    let mut collector = match si_windows::DiskPerformanceCollector::new() {
        Ok(collector) => Some(collector),
        Err(error) => {
            tracing::error!(%error, "could not initialize Windows disk performance counters");
            None
        }
    };
    let mut next_sample = Instant::now();
    let mut active_interval_ms = interval_ms.load(Ordering::Relaxed).max(500);
    let mut was_enabled = monitoring_enabled.load(Ordering::Relaxed);

    while !stop.load(Ordering::Relaxed) {
        if refresh_receiver.try_recv().is_ok() {
            disks = discover_physical_disks();
            if let Some(collector) = collector.as_mut() {
                collector.reset_baselines();
            }
            if let Err(error) =
                worker_sender.try_send(PerformanceWorkerMessage::Devices(disks.clone()))
            {
                if matches!(error, mpsc::TrySendError::Disconnected(_)) {
                    break;
                }
            }
        }

        let configured_interval_ms = interval_ms.load(Ordering::Relaxed).max(500);
        if configured_interval_ms != active_interval_ms {
            active_interval_ms = configured_interval_ms;
            next_sample = Instant::now();
        }

        let enabled = monitoring_enabled.load(Ordering::Relaxed);
        if !enabled {
            if was_enabled {
                if let Some(collector) = collector.as_mut() {
                    collector.reset_baselines();
                }
                was_enabled = false;
            }
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        if !was_enabled {
            if let Some(collector) = collector.as_mut() {
                collector.reset_baselines();
            }
            next_sample = Instant::now();
            was_enabled = true;
        }

        if Instant::now() < next_sample {
            thread::sleep(
                Duration::from_millis(100)
                    .min(next_sample.saturating_duration_since(Instant::now())),
            );
            continue;
        }

        let disk_ids = disks.iter().map(|disk| disk.id.clone()).collect::<Vec<_>>();
        let samples = if let Some(collector) = collector.as_mut() {
            collector.sample(&disk_ids)
        } else {
            let sampled_at = chrono::Utc::now();
            disk_ids
                .iter()
                .map(|disk_id| DiskPerformanceSample {
                    disk_id: disk_id.clone(),
                    sampled_at,
                    read_bytes_per_second: None,
                    write_bytes_per_second: None,
                    read_iops: None,
                    write_iops: None,
                    total_iops: None,
                    active_time_percent: None,
                    read_response_time_ms: None,
                    write_response_time_ms: None,
                    average_response_time_ms: None,
                    queue_length: None,
                    error: Some("Windows PDH collector initialization failed".to_owned()),
                })
                .collect()
        };

        if !samples.is_empty() {
            match worker_sender.try_send(PerformanceWorkerMessage::Samples(samples.clone())) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    tracing::debug!("dropping stale disk performance UI update");
                }
                Err(mpsc::TrySendError::Disconnected(_)) => break,
            }
            let persistable = samples
                .into_iter()
                .filter(|sample| {
                    sample.read_bytes_per_second.is_some()
                        || sample.write_bytes_per_second.is_some()
                        || sample.read_iops.is_some()
                        || sample.write_iops.is_some()
                        || sample.active_time_percent.is_some()
                        || sample.average_response_time_ms.is_some()
                })
                .collect::<Vec<_>>();
            if !persistable.is_empty() {
                match database_sender.try_send(PerformanceDbCommand::Save(persistable)) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        tracing::warn!("performance database queue full; dropping sample batch");
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        }

        let interval = Duration::from_millis(active_interval_ms);
        next_sample = Instant::now() + interval;
    }
}

fn run_performance_database_worker(
    database_path: PathBuf,
    receiver: mpsc::Receiver<PerformanceDbCommand>,
    history_sender: mpsc::SyncSender<PerformanceHistoryResult>,
    stop: Arc<AtomicBool>,
    retention_days: Arc<AtomicU64>,
) {
    let database = match Database::open(database_path) {
        Ok(database) => database,
        Err(error) => {
            tracing::error!(%error, "performance history database worker failed to open database");
            while !stop.load(Ordering::Relaxed) {
                match receiver.recv_timeout(Duration::from_millis(250)) {
                    Ok(PerformanceDbCommand::Load { disk_id, range }) => {
                        let _ = history_sender.try_send(PerformanceHistoryResult {
                            disk_id,
                            range,
                            result: Err(error.to_string()),
                        });
                    }
                    Ok(PerformanceDbCommand::Save(samples)) => {
                        tracing::error!(
                            count = samples.len(),
                            "cannot save performance samples because the database is unavailable"
                        );
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            return;
        }
    };
    tracing::info!("performance history database worker started");
    let retention = retention_days
        .load(Ordering::Relaxed)
        .min(u64::from(u32::MAX)) as u32;
    if let Err(error) = database.delete_old_performance_samples(retention) {
        tracing::error!(%error, "failed to apply initial performance sample retention");
    }
    let mut last_cleanup = Instant::now();
    let mut last_flush = Instant::now();
    let mut pending = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match receiver.recv_timeout(Duration::from_millis(250)) {
            Ok(PerformanceDbCommand::Save(samples)) => {
                pending.extend(samples);
            }
            Ok(PerformanceDbCommand::Load { disk_id, range }) => {
                flush_performance_batch(&database, &mut pending);
                last_flush = Instant::now();
                let since = chrono::Utc::now() - chrono::Duration::seconds(range.seconds());
                let result = database
                    .performance_history(&disk_id, since, 10_000)
                    .map_err(|error| error.to_string());
                if history_sender
                    .try_send(PerformanceHistoryResult {
                        disk_id,
                        range,
                        result,
                    })
                    .is_err()
                {
                    tracing::debug!("dropping stale performance history response");
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if last_cleanup.elapsed() >= Duration::from_secs(24 * 60 * 60) {
            let retention = retention_days
                .load(Ordering::Relaxed)
                .min(u64::from(u32::MAX)) as u32;
            if let Err(error) = database.delete_old_performance_samples(retention) {
                tracing::error!(%error, "failed to apply performance sample retention");
            }
            last_cleanup = Instant::now();
        }
        if pending.len() >= 256 || last_flush.elapsed() >= Duration::from_secs(5) {
            flush_performance_batch(&database, &mut pending);
            last_flush = Instant::now();
        }
    }
    while let Ok(command) = receiver.try_recv() {
        if let PerformanceDbCommand::Save(samples) = command {
            pending.extend(samples);
        }
    }
    flush_performance_batch(&database, &mut pending);
}

fn flush_performance_batch(database: &Database, pending: &mut Vec<DiskPerformanceSample>) {
    if pending.is_empty() {
        return;
    }
    if let Err(error) = database.save_performance_samples(pending) {
        tracing::error!(%error, count = pending.len(), "failed to persist performance samples");
    }
    pending.clear();
}

impl App for StorageInsightApp {
    fn update(&mut self, ctx: &Context, _frame: &mut Frame) {
        #[cfg(windows)]
        self.process_tray_actions(ctx);

        let tray_available = {
            #[cfg(windows)]
            {
                self.tray.is_some()
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        if ctx.input(|input| input.viewport().close_requested()) {
            if !self.force_exit && self.config.hide_to_tray_on_close && tray_available {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                self.force_exit = true;
            }
        }

        apply_visual_theme(ctx, self.config.theme);
        self.performance.interval_ms.store(
            self.config.monitoring_interval_ms.max(500),
            Ordering::Relaxed,
        );
        self.performance.retention_days.store(
            u64::from(self.config.performance_history_retention_days.max(1)),
            Ordering::Relaxed,
        );
        let previous_disks = self
            .physical_disks
            .iter()
            .map(|disk| disk.id.clone())
            .collect::<HashSet<_>>();
        let new_samples = self.performance.poll(&mut self.physical_disks);
        self.alerts
            .process_performance_samples(&self.database, &self.config, &new_samples);
        let current_disks = self
            .physical_disks
            .iter()
            .map(|disk| disk.id.clone())
            .collect::<HashSet<_>>();
        for disk_id in previous_disks.difference(&current_disks) {
            self.alerts.record_device_loss(&self.database, disk_id);
        }
        for disk_id in current_disks.difference(&previous_disks) {
            let key = format!("{disk_id}:device-disconnected");
            if let Err(error) = self.database.resolve_alert_event(&key) {
                tracing::error!(%error, condition = %key, "failed to resolve device-disconnect alert");
            }
        }
        poll_duplicate_state(&mut self.duplicates);
        poll_export_state(&mut self.exports);
        self.alerts.refresh(&self.database, false);
        self.alerts
            .cleanup(&self.database, self.config.alert_history_retention_days);
        if self.duplicates.worker_receiver.is_some()
            || self.duplicates.recycle_receiver.is_some()
            || self.exports.worker_receiver.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.performance.is_monitoring_enabled() || tray_available {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        poll_analyzer(&mut self.analyzer, &self.database);
        poll_health(
            &mut self.health_receiver,
            &mut self.health_reports,
            &self.database,
            f32::from(self.config.temperature_warning_celsius),
            f32::from(self.config.temperature_critical_celsius),
            self.config.health_history_retention_days,
            self.config.enable_drive_health_alerts,
            &mut self.alerts,
        );
        if self.health_receiver.is_none()
            && self.last_health_collection.elapsed()
                >= Duration::from_secs(self.config.health_collection_interval_seconds.max(300))
        {
            start_health_collection(
                &self.physical_disks,
                &mut self.health_receiver,
                self.config.temperature_warning_celsius,
                self.config.temperature_critical_celsius,
            );
            self.last_health_collection = Instant::now();
        }

        TopBottomPanel::top("title_bar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(
                    RichText::new("STORAGE INSIGHT")
                        .color(ui.visuals().text_color())
                        .strong(),
                );
                ui.separator();
                ui.label(RichText::new("2.0").color(Color32::from_rgb(88, 166, 255)));
            });
            ui.add_space(6.0);
        });

        SidePanel::left("navigation")
            .exact_width(220.0)
            .resizable(false)
            .show(ctx, |ui| {
                ui.add_space(16.0);
                navigation_item(
                    ui,
                    "Dashboard",
                    NavigationPage::Dashboard,
                    &mut self.active_page,
                );
                navigation_item(
                    ui,
                    "Storage Analyzer",
                    NavigationPage::StorageAnalyzer,
                    &mut self.active_page,
                );
                navigation_item(
                    ui,
                    "Drive Health",
                    NavigationPage::DriveHealth,
                    &mut self.active_page,
                );
                navigation_item(
                    ui,
                    "Performance",
                    NavigationPage::Performance,
                    &mut self.active_page,
                );
                navigation_item(
                    ui,
                    "File Intelligence",
                    NavigationPage::FileIntelligence,
                    &mut self.active_page,
                );
                navigation_item(
                    ui,
                    "Alert Center",
                    NavigationPage::Alerts,
                    &mut self.active_page,
                );
                navigation_item(
                    ui,
                    "Export Reports",
                    NavigationPage::Reports,
                    &mut self.active_page,
                );
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(12.0);
                    navigation_item(
                        ui,
                        "Settings",
                        NavigationPage::Settings,
                        &mut self.active_page,
                    );
                });
            });

        let warning_temperature = self.config.temperature_warning_celsius;
        let critical_temperature = self.config.temperature_critical_celsius;
        CentralPanel::default().show(ctx, |ui| {
            render_page(
                ui,
                &mut self.active_page,
                &mut self.config,
                &mut self.status_message,
                &self.physical_disks,
                &mut self.selected_disk,
                &mut self.analyzer,
                &self.database,
                &self.health_reports,
                &mut self.selected_health_drive,
                &mut self.health_history,
                &mut self.health_receiver,
                warning_temperature,
                critical_temperature,
                &mut self.performance,
                &mut self.duplicates,
                &mut self.alerts,
                &mut self.exports,
                &self.database_path,
                tray_available,
                &mut self.saved_auto_start,
            );
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(&self.status_message);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("Database: {}", self.database_path.display()));
                });
            });
        });
    }
}

#[cfg(windows)]
impl StorageInsightApp {
    fn process_tray_actions(&mut self, ctx: &Context) {
        let actions = self
            .tray
            .as_ref()
            .map(si_windows::TrayController::poll_actions)
            .unwrap_or_default();
        for action in actions {
            match action {
                si_windows::TrayAction::Open => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                si_windows::TrayAction::ToggleMonitoring => {
                    let enabled = !self.performance.is_monitoring_enabled();
                    self.performance.set_monitoring_enabled(enabled);
                    self.status_message = if enabled {
                        "Disk monitoring started".to_owned()
                    } else {
                        "Disk monitoring stopped".to_owned()
                    };
                }
                si_windows::TrayAction::Exit => {
                    self.force_exit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }
}

impl Drop for StorageInsightApp {
    fn drop(&mut self) {
        self.performance.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.performance.sampler_thread.take() {
            if worker.join().is_err() {
                tracing::error!("disk performance sampler thread panicked during shutdown");
            }
        }
        if let Some(worker) = self.performance.database_thread.take() {
            if worker.join().is_err() {
                tracing::error!("performance history worker panicked during shutdown");
            }
        }
        if let Some(cancel) = &self.analyzer.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.analyzer.thread_rx.take();
        if let Some(worker) = self.analyzer.worker_thread.take() {
            if worker.join().is_err() {
                tracing::error!("storage analyzer worker panicked during shutdown");
            }
        }
        if let Some(cancel) = &self.duplicates.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.duplicates.progress_receiver.take();
        self.duplicates.worker_receiver.take();
        if let Some(worker) = self.duplicates.worker_thread.take() {
            if worker.join().is_err() {
                tracing::error!("duplicate scan worker panicked during shutdown");
            }
        }
        if let Some(worker) = self.duplicates.recycle_thread.take() {
            if worker.join().is_err() {
                tracing::error!("Recycle Bin worker panicked during shutdown");
            }
        }
    }
}

fn apply_visual_theme(ctx: &Context, theme: Theme) {
    let mut visuals = match theme {
        Theme::Dark => Visuals::dark(),
        Theme::Light => Visuals::light(),
    };
    visuals.window_fill = if theme == Theme::Dark {
        Color32::from_rgb(13, 18, 27)
    } else {
        Color32::from_rgb(246, 248, 252)
    };
    visuals.panel_fill = if theme == Theme::Dark {
        Color32::from_rgb(18, 24, 35)
    } else {
        Color32::from_rgb(238, 242, 247)
    };
    ctx.set_visuals(visuals);
}

fn navigation_item(
    ui: &mut Ui,
    label: &str,
    page: NavigationPage,
    active_page: &mut NavigationPage,
) {
    let selected = *active_page == page;
    let text = if selected {
        RichText::new(label)
            .strong()
            .color(Color32::from_rgb(95, 174, 255))
    } else {
        RichText::new(label)
    };
    if ui
        .add_sized(
            [196.0, 36.0],
            egui::Button::new(text).fill(if selected {
                Color32::from_rgba_premultiplied(35, 70, 110, 160)
            } else {
                Color32::TRANSPARENT
            }),
        )
        .clicked()
    {
        *active_page = page;
        tracing::info!(?page, "navigation changed");
    }
}

#[allow(clippy::too_many_arguments)]
fn render_page(
    ui: &mut Ui,
    page: &mut NavigationPage,
    config: &mut AppConfig,
    status_message: &mut String,
    physical_disks: &[PhysicalDrive],
    selected_disk: &mut Option<String>,
    analyzer: &mut AnalyzerState,
    database: &Database,
    health_reports: &[DriveHealthReport],
    selected_health_drive: &mut Option<String>,
    health_history: &mut Vec<si_storage::HealthHistoryRecord>,
    health_receiver: &mut Option<mpsc::Receiver<Vec<DriveHealthReport>>>,
    warning_temperature: u8,
    critical_temperature: u8,
    performance: &mut PerformanceState,
    duplicates: &mut DuplicateState,
    alerts: &mut AlertsUiState,
    exports: &mut ExportState,
    database_path: &Path,
    tray_available: bool,
    saved_auto_start: &mut bool,
) {
    #[cfg(not(windows))]
    let _ = tray_available;

    match *page {
        NavigationPage::Dashboard => {
            ui.add_space(12.0);
            ui.heading("Dashboard");
            ui.label("Storage overview");
            ui.add_space(16.0);
            let volume_count: usize = physical_disks.iter().map(|disk| disk.volumes.len()).sum();
            let critical_health_count = health_reports
                .iter()
                .filter(|report| report.assessment.status == HealthStatus::Critical)
                .count();
            let warning_health_count = health_reports
                .iter()
                .filter(|report| report.assessment.status == HealthStatus::Warning)
                .count();
            let health_summary = if health_reports.is_empty() {
                "Collecting".to_owned()
            } else if critical_health_count > 0 {
                format!("{critical_health_count} critical")
            } else if warning_health_count > 0 {
                format!("{warning_health_count} warning")
            } else if health_reports
                .iter()
                .all(|report| report.assessment.status == HealthStatus::Healthy)
            {
                "No issues detected".to_owned()
            } else {
                "Limited data".to_owned()
            };
            ui.horizontal_wrapped(|ui| {
                overview_card(
                    ui,
                    "PHYSICAL DISKS",
                    &physical_disks.len().to_string(),
                    "Enumerated storage devices",
                );
                overview_card(
                    ui,
                    "VOLUMES",
                    &volume_count.to_string(),
                    "Mapped drive letters and volumes",
                );
                overview_card(
                    ui,
                    "DRIVE HEALTH",
                    &health_summary,
                    "See Drive Health for provider details",
                );
                overview_card(
                    ui,
                    "MONITORING",
                    if performance.is_monitoring_enabled() {
                        "Running"
                    } else {
                        "Stopped"
                    },
                    "Disk performance collection",
                );
                overview_card(
                    ui,
                    "CRITICAL ALERTS",
                    &alerts.critical_count.to_string(),
                    "Currently active critical findings",
                );
                overview_card(
                    ui,
                    "UNREAD ALERTS",
                    &alerts.unread_count.to_string(),
                    "Unacknowledged alert history",
                );
            });
            ui.horizontal(|ui| {
                if ui
                    .button(if performance.is_monitoring_enabled() {
                        "Stop monitoring"
                    } else {
                        "Start monitoring"
                    })
                    .clicked()
                {
                    let enabled = !performance.is_monitoring_enabled();
                    performance.set_monitoring_enabled(enabled);
                }
                if ui.button("Find duplicate files").clicked() {
                    *page = NavigationPage::FileIntelligence;
                }
                if ui.button("Open Alerts Center").clicked() {
                    *page = NavigationPage::Alerts;
                }
            });
            ui.add_space(8.0);
            ui.heading("Recent important events");
            let recent = alerts
                .history
                .iter()
                .filter(|alert| alert.severity == "critical" || alert.severity == "warning")
                .take(5)
                .cloned()
                .collect::<Vec<_>>();
            if recent.is_empty() {
                ui.label("No persisted critical or warning events.");
            } else {
                for alert in recent {
                    ui.label(format!(
                        "{} · {} · {} · {}",
                        alert.severity,
                        alert.device_id.as_deref().unwrap_or("System"),
                        alert.occurred_at,
                        alert.explanation
                    ));
                }
            }
            ui.add_space(16.0);
            ui.heading("Physical disks");
            if physical_disks.is_empty() {
                ui.label("No accessible physical disks were found.");
            } else {
                ui.horizontal_wrapped(|ui| {
                    for disk in physical_disks.iter() {
                        physical_disk_card(ui, disk, selected_disk);
                    }
                });
            }

            ui.add_space(16.0);
            ui.heading("Live disk activity");
            if !performance.is_monitoring_enabled() {
                ui.label("Monitoring is stopped; live metrics are unavailable.");
            } else if physical_disks.is_empty() {
                ui.label("No physical disks are available for monitoring.");
            } else {
                ui.horizontal_wrapped(|ui| {
                    for disk in physical_disks.iter() {
                        let sample = performance.live_samples.get(&disk.id);
                        ui.group(|ui| {
                            ui.label(RichText::new(&disk.name).strong());
                            ui.label(format!(
                                "Read: {}",
                                format_performance_rate(
                                    sample.and_then(|sample| sample.read_bytes_per_second)
                                )
                            ));
                            ui.label(format!(
                                "Write: {}",
                                format_performance_rate(
                                    sample.and_then(|sample| sample.write_bytes_per_second)
                                )
                            ));
                        });
                    }
                });
            }

            if let Some(selected) = selected_disk.clone() {
                if let Some(disk) = physical_disks.iter().find(|item| item.id == selected) {
                    ui.add_space(16.0);
                    ui.separator();
                    ui.heading(format!("Disk details - {}", disk.name));
                    ui.label(format!("Type: {}", disk.interface));
                    ui.label(format!(
                        "Capacity: {}",
                        disk.capacity_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "Unavailable".to_owned())
                    ));
                    ui.label(format!(
                        "Model: {}",
                        disk.model.as_deref().unwrap_or("Unavailable")
                    ));
                    ui.label(format!(
                        "Serial: {}",
                        disk.serial.as_deref().unwrap_or("Unavailable")
                    ));
                    ui.label(format!(
                        "Removable: {}",
                        if disk.removable { "Yes" } else { "No" }
                    ));
                    ui.label(format!("Health: {:?}", disk.health));

                    ui.add_space(8.0);
                    ui.heading("Volumes");
                    if disk.volumes.is_empty() {
                        ui.label("No mapped volume was found.");
                    } else {
                        for volume in &disk.volumes {
                            volume_row(ui, volume);
                        }
                    }
                }
            }
        }
        NavigationPage::StorageAnalyzer => {
            render_storage_analyzer(ui, analyzer, database, status_message);
        }
        NavigationPage::DriveHealth => render_drive_health(
            ui,
            physical_disks,
            DriveHealthUi {
                reports: health_reports,
                selected_drive: selected_health_drive,
                history: health_history,
                database,
                receiver: health_receiver,
                warning_temperature,
                critical_temperature,
            },
        ),
        NavigationPage::Performance => {
            render_performance_monitor(ui, physical_disks, config, performance);
        }
        NavigationPage::FileIntelligence => {
            render_duplicate_finder(ui, duplicates, physical_disks, config, status_message);
        }
        NavigationPage::Alerts => {
            render_alert_center(ui, alerts, database);
        }
        NavigationPage::Reports => {
            render_export_page(
                ui,
                exports,
                database_path,
                physical_disks,
                analyzer,
                duplicates,
            );
        }
        NavigationPage::Settings => {
            ui.heading("Settings");
            ui.horizontal(|ui| {
                ui.label("Theme");
                let mut dark = config.theme == Theme::Dark;
                if ui.toggle_value(&mut dark, "Dark").changed() {
                    config.theme = if dark { Theme::Dark } else { Theme::Light };
                }
            });
            ui.add_space(8.0);
            ui.label("Monitoring interval");
            ui.add(
                egui::Slider::new(&mut config.monitoring_interval_ms, 500..=60_000).suffix(" ms"),
            );
            ui.label("Data retention");
            ui.add(egui::Slider::new(&mut config.data_retention_days, 1..=365).suffix(" days"));
            ui.label("Performance history retention");
            ui.add(
                egui::Slider::new(&mut config.performance_history_retention_days, 1..=3_650)
                    .suffix(" days"),
            );
            ui.label("Health history retention");
            ui.add(
                egui::Slider::new(&mut config.health_history_retention_days, 1..=3_650)
                    .suffix(" days"),
            );
            ui.label("Alert history retention");
            ui.add(
                egui::Slider::new(&mut config.alert_history_retention_days, 1..=3_650)
                    .suffix(" days"),
            );
            ui.label("Drive health collection interval");
            ui.add(
                egui::Slider::new(&mut config.health_collection_interval_seconds, 300..=86_400)
                    .suffix(" seconds"),
            );
            ui.label("Temperature warning threshold");
            ui.add(
                egui::Slider::new(&mut config.temperature_warning_celsius, 40..=90).suffix(" C"),
            );
            ui.label("Temperature critical threshold");
            ui.add(
                egui::Slider::new(&mut config.temperature_critical_celsius, 50..=100).suffix(" C"),
            );
            ui.label("High disk activity alert");
            ui.horizontal(|ui| {
                ui.add(
                    egui::Slider::new(&mut config.high_activity_threshold_percent, 50..=100)
                        .suffix(" %"),
                );
                ui.add(
                    egui::Slider::new(&mut config.high_activity_duration_seconds, 1..=600)
                        .suffix(" s"),
                );
            });
            ui.label("High response-time alert");
            ui.horizontal(|ui| {
                ui.add(
                    egui::Slider::new(&mut config.response_time_threshold_ms, 1..=2_000)
                        .suffix(" ms"),
                );
                ui.add(
                    egui::Slider::new(&mut config.response_time_duration_seconds, 1..=600)
                        .suffix(" s"),
                );
            });
            ui.label("Duplicate hash workers");
            ui.add(egui::Slider::new(&mut config.duplicate_hash_threads, 1..=8));
            ui.checkbox(
                &mut config.enable_drive_health_alerts,
                "Enable drive health alerts",
            );
            ui.checkbox(
                &mut config.enable_performance_alerts,
                "Enable high-activity and response-time alerts",
            );
            ui.checkbox(
                &mut config.enable_monitoring_error_alerts,
                "Enable monitoring error alerts",
            );
            #[cfg(windows)]
            {
                if tray_available {
                    ui.checkbox(
                        &mut config.hide_to_tray_on_close,
                        "Hide to system tray when closing the window",
                    );
                } else {
                    ui.label(
                        "Close-to-tray is unavailable because the tray icon could not be created.",
                    );
                }
                ui.checkbox(
                    &mut config.auto_start_with_windows,
                    "Start Storage Insight when I sign in to Windows",
                );
            }
            if ui.button("Save settings").clicked() {
                match save_config(config) {
                    Ok(()) => {
                        #[cfg(windows)]
                        match si_windows::set_auto_start_with_windows(
                            config.auto_start_with_windows,
                        ) {
                            Ok(()) => {
                                *saved_auto_start = config.auto_start_with_windows;
                                *status_message = "Settings saved".to_owned();
                                tracing::info!("settings saved");
                            }
                            Err(error) => {
                                config.auto_start_with_windows = *saved_auto_start;
                                let rollback = save_config(config);
                                *status_message = match rollback {
                                    Ok(()) => format!(
                                        "Could not update Windows startup setting; previous setting restored: {error}"
                                    ),
                                    Err(save_error) => format!(
                                        "Could not update Windows startup setting ({error}); configuration rollback also failed ({save_error})"
                                    ),
                                };
                                tracing::error!(%error, "failed to update Windows startup setting");
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            *saved_auto_start = config.auto_start_with_windows;
                            *status_message = "Settings saved".to_owned();
                            tracing::info!("settings saved");
                        }
                    }
                    Err(error) => {
                        *status_message = format!("Could not save settings: {error}");
                        tracing::error!(%error, "failed to save settings");
                    }
                }
            }
        }
    }
}

fn poll_export_state(state: &mut ExportState) {
    let Some(receiver) = state.worker_receiver.as_ref() else {
        return;
    };
    match receiver.try_recv() {
        Ok(result) => {
            state.worker_receiver = None;
            state.message = Some(match result {
                Ok(message) => message,
                Err(error) => format!("Report export failed: {error}"),
            });
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            state.worker_receiver = None;
            state.message = Some("Report export worker stopped unexpectedly.".to_owned());
        }
        Err(mpsc::TryRecvError::Empty) => {}
    }
}

fn render_export_page(
    ui: &mut Ui,
    state: &mut ExportState,
    database_path: &Path,
    disks: &[PhysicalDrive],
    analyzer: &AnalyzerState,
    duplicates: &DuplicateState,
) {
    ui.add_space(12.0);
    ui.heading("Export & Reports");
    ui.label(
        "Reports are generated in the background and saved through the Windows Save File dialog.",
    );
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("report-kind")
            .selected_text(state.kind.label())
            .show_ui(ui, |ui| {
                for kind in [
                    ExportKind::DiskInventory,
                    ExportKind::AnalyzerResults,
                    ExportKind::DuplicateGroups,
                    ExportKind::DriveHealth,
                    ExportKind::PerformanceHistory,
                    ExportKind::AlertsHistory,
                ] {
                    ui.selectable_value(&mut state.kind, kind, kind.label());
                }
            });
        egui::ComboBox::from_id_salt("report-format")
            .selected_text(report_format_label(state.format))
            .show_ui(ui, |ui| {
                for format in [ReportFormat::Csv, ReportFormat::Json, ReportFormat::Html] {
                    ui.selectable_value(&mut state.format, format, report_format_label(format));
                }
            });
        egui::ComboBox::from_id_salt("report-period")
            .selected_text(format!("Period: {}", state.period.label()))
            .show_ui(ui, |ui| {
                for period in [
                    ReportPeriod::Day,
                    ReportPeriod::Week,
                    ReportPeriod::Month,
                    ReportPeriod::All,
                ] {
                    ui.selectable_value(&mut state.period, period, period.label());
                }
            });
    });
    ui.label("The selected period applies to saved health, performance, and alert history.");
    ui.label(
        "CSV flattens fields into UTF-8 columns; JSON retains structure; HTML is self-contained.",
    );
    if ui
        .add_enabled(
            state.worker_receiver.is_none(),
            egui::Button::new("Choose location and export"),
        )
        .clicked()
    {
        start_report_export(
            state,
            database_path.to_path_buf(),
            disks.to_vec(),
            analyzer.summary.clone(),
            duplicates.result.clone(),
        );
    }
    if state.worker_receiver.is_some() {
        ui.spinner();
        ui.label("Preparing report and waiting for save location...");
    }
    if let Some(message) = &state.message {
        ui.label(message);
    }
}

fn report_format_label(format: ReportFormat) -> &'static str {
    match format {
        ReportFormat::Csv => "CSV",
        ReportFormat::Json => "JSON",
        ReportFormat::Html => "HTML",
    }
}

fn start_report_export(
    state: &mut ExportState,
    database_path: PathBuf,
    disks: Vec<PhysicalDrive>,
    analyzer: Option<Arc<ScanSummary>>,
    duplicates: Option<Arc<DuplicateScanResult>>,
) {
    let snapshot = ExportSnapshot {
        kind: state.kind,
        format: state.format,
        period: state.period,
        disks,
        analyzer,
        duplicates,
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let result = (|| -> anyhow::Result<String> {
            let database = Database::open(database_path)?;
            let since = snapshot.period.since();
            let data = match snapshot.kind {
                ExportKind::DiskInventory => serde_json::to_value(&snapshot.disks)?,
                ExportKind::AnalyzerResults => {
                    let summary = snapshot
                        .analyzer
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("run a Storage Analyzer scan first"))?;
                    serde_json::to_value(summary.as_ref())?
                }
                ExportKind::DuplicateGroups => {
                    let result = snapshot
                        .duplicates
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("run a duplicate scan first"))?;
                    if result.groups.is_empty() {
                        anyhow::bail!("the latest duplicate scan contains no groups to export");
                    }
                    serde_json::to_value(&result.groups)?
                }
                ExportKind::DriveHealth => {
                    serde_json::to_value(database.health_reports_since(since, 10_000)?)?
                }
                ExportKind::PerformanceHistory => {
                    serde_json::to_value(database.performance_history_all(since, 100_000)?)?
                }
                ExportKind::AlertsHistory => {
                    let alerts = database
                        .list_alert_events(10_000)?
                        .into_iter()
                        .filter(|alert| {
                            chrono::DateTime::parse_from_rfc3339(&alert.occurred_at)
                                .map(|timestamp| timestamp >= since)
                                .unwrap_or(false)
                        })
                        .collect::<Vec<_>>();
                    serde_json::to_value(alerts)?
                }
            };
            let generated_at = chrono::Utc::now();
            let bytes = si_core::reports::render_report(
                snapshot.kind.label(),
                generated_at,
                &data,
                snapshot.format,
            )
            .map_err(|error| anyhow::anyhow!("could not render report: {error}"))?;
            let default_name = format!(
                "{}.{}",
                snapshot.kind.file_stem(),
                snapshot.format.extension()
            );
            let Some(path) =
                si_windows::save_report_dialog(&default_name, snapshot.format.extension())?
            else {
                return Ok("Report export cancelled.".to_owned());
            };
            std::fs::write(&path, bytes)?;
            tracing::info!(
                report = snapshot.kind.label(),
                path = %path.display(),
                "report exported"
            );
            Ok(format!("Report saved to {}", path.display()))
        })()
        .map_err(|error| error.to_string());
        let _ = sender.send(result);
    });
    state.worker_receiver = Some(receiver);
    state.message = Some("Preparing report...".to_owned());
}

fn render_alert_center(ui: &mut Ui, state: &mut AlertsUiState, database: &Database) {
    ui.add_space(12.0);
    ui.heading("Alerts Center");
    ui.label("Events are generated only from available device-reported or measured data.");
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("Active critical: {}", state.critical_count));
        ui.label(format!("Unread: {}", state.unread_count));
        egui::ComboBox::from_id_salt("alert-severity-filter")
            .selected_text(format!("Severity: {}", state.severity_filter))
            .show_ui(ui, |ui| {
                for severity in ["All", "Critical", "Warning", "Info"] {
                    ui.selectable_value(&mut state.severity_filter, severity.to_owned(), severity);
                }
            });
        let mut devices = state
            .history
            .iter()
            .filter_map(|alert| alert.device_id.clone())
            .collect::<Vec<_>>();
        devices.sort();
        devices.dedup();
        egui::ComboBox::from_id_salt("alert-device-filter")
            .selected_text(format!("Device: {}", state.device_filter))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.device_filter, "All".to_owned(), "All devices");
                for device in devices {
                    ui.selectable_value(&mut state.device_filter, device.clone(), device);
                }
            });
        if ui.button("Refresh").clicked() {
            state.refresh(database, true);
        }
    });
    if let Some(error) = &state.error {
        ui.colored_label(Color32::LIGHT_RED, error);
    }

    let filtered = state
        .history
        .iter()
        .filter(|alert| {
            alert_severity_matches(&alert.severity, &state.severity_filter)
                && (state.device_filter == "All"
                    || alert.device_id.as_deref() == Some(state.device_filter.as_str()))
        })
        .cloned()
        .collect::<Vec<_>>();
    if filtered.is_empty() {
        ui.add_space(16.0);
        ui.label("No alerts match these filters.");
        return;
    }
    egui::ScrollArea::vertical().show(ui, |ui| {
        for alert in filtered {
            egui::Frame::group(ui.style())
                .fill(ui.visuals().faint_bg_color)
                .inner_margin(10.0)
                .rounding(6.0)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(format!(
                            "{} · {}",
                            alert.severity.to_uppercase(),
                            alert.category
                        ));
                        ui.label(if alert.active { "Active" } else { "Resolved" });
                        ui.label(if alert.acknowledged {
                            "Acknowledged"
                        } else {
                            "Unread"
                        });
                    });
                    ui.label(format!(
                        "Time: {} · Device: {}",
                        alert.occurred_at,
                        alert.device_id.as_deref().unwrap_or("System")
                    ));
                    ui.label(&alert.explanation);
                    if let Some(metric) = &alert.metric_value {
                        ui.monospace(format!("Metric: {metric}"));
                    }
                    ui.label(format!(
                        "Source: {} · Seen {} time(s), latest {}",
                        alert.source, alert.occurrences, alert.last_seen_at
                    ));
                    if !alert.acknowledged && ui.button("Acknowledge").clicked() {
                        match database.acknowledge_alert_event(&alert.id) {
                            Ok(true) => state.refresh(database, true),
                            Ok(false) => {}
                            Err(error) => {
                                state.error = Some(format!("Could not acknowledge alert: {error}"));
                                tracing::error!(%error, id = %alert.id, "failed to acknowledge alert");
                            }
                        }
                    }
                });
            ui.add_space(4.0);
        }
    });
}

fn alert_severity_matches(severity: &str, filter: &str) -> bool {
    if filter.eq_ignore_ascii_case("all") {
        return true;
    }
    if filter.eq_ignore_ascii_case("info") || filter.eq_ignore_ascii_case("information") {
        return severity.eq_ignore_ascii_case("info")
            || severity.eq_ignore_ascii_case("information");
    }
    severity.eq_ignore_ascii_case(filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_filter_matches_persisted_information_severity() {
        assert!(alert_severity_matches("information", "Info"));
        assert!(alert_severity_matches("INFO", "Info"));
        assert!(!alert_severity_matches("warning", "Info"));
        assert!(alert_severity_matches("critical", "All"));
    }

    #[test]
    fn config_replacement_preserves_complete_content() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "storage-insight-config-test-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("config.toml");

        write_config_atomically(&path, b"theme = \"dark\"\n").unwrap();
        write_config_atomically(&path, b"theme = \"light\"\n").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"theme = \"light\"\n");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn treemap_keeps_only_the_largest_five_hundred_matching_items() {
        let root = PathBuf::from("root");
        let mut entries = (1..=600)
            .map(|size| {
                let name = format!("file-{size:04}.bin");
                ScanEntry {
                    path: root.join(&name),
                    name,
                    is_directory: false,
                    size_bytes: size,
                    modified_unix_seconds: None,
                    extension: Some("bin".to_owned()),
                    hidden: false,
                    system: false,
                    reparse_point: false,
                    symlink: false,
                }
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            scan_entry_parent(left)
                .cmp(scan_entry_parent(right))
                .then_with(|| left.path.cmp(&right.path))
        });

        let items = treemap_items(&entries, &root, "All", "");

        assert_eq!(items.len(), 500);
        assert_eq!(items.first().unwrap().size, 600);
        assert_eq!(items.last().unwrap().size, 101);
        assert_eq!(
            find_scan_entry(&entries, &items[0].path).map(|entry| entry.size_bytes),
            Some(600)
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuplicateSort {
    Size,
    Copies,
    Path,
}

fn poll_duplicate_state(state: &mut DuplicateState) {
    if let Some(receiver) = state.progress_receiver.as_ref() {
        while let Ok(progress) = receiver.try_recv() {
            state.progress = Some(progress);
        }
    }
    let mut completed = None;
    let mut disconnected = false;
    if let Some(receiver) = state.worker_receiver.as_ref() {
        match receiver.try_recv() {
            Ok(result) => completed = Some(result),
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                disconnected = true;
            }
        }
    }
    if let Some(result) = completed {
        state.worker_receiver = None;
        state.progress_receiver = None;
        state.cancel = None;
        if let Some(worker) = state.worker_thread.take() {
            if worker.join().is_err() {
                tracing::error!("duplicate scan worker panicked");
            }
        }
        match result {
            Ok(result) => {
                state.selected_paths.clear();
                state.progress = Some(DuplicateScanProgress {
                    files_examined: result.files_examined,
                    files_checked: result.files_checked,
                    groups_found: result.groups.len() as u64,
                    errors: result.error_count,
                    skipped_system_files: result.skipped_system_files,
                    skipped_changed_files: result.skipped_changed_files,
                    current_path: String::new(),
                    complete: true,
                });
                state.message = Some(if result.cancelled {
                    "Duplicate scan cancelled; partial results were discarded.".to_owned()
                } else {
                    "Duplicate scan completed.".to_owned()
                });
                state.result = Some(Arc::new(result));
            }
            Err(error) => {
                state.result = None;
                state.message = Some(format!("Duplicate scan failed: {error}"));
            }
        }
    } else if disconnected {
        state.worker_receiver = None;
        state.progress_receiver = None;
        state.cancel = None;
        if let Some(worker) = state.worker_thread.take() {
            if worker.join().is_err() {
                tracing::error!("duplicate scan worker panicked");
            }
        }
        state.message = Some("Duplicate scan worker stopped unexpectedly.".to_owned());
    }

    if let Some(receiver) = state.recycle_receiver.as_ref() {
        match receiver.try_recv() {
            Ok(result) => {
                state.recycle_running = false;
                state.recycle_receiver = None;
                if let Some(worker) = state.recycle_thread.take() {
                    if worker.join().is_err() {
                        tracing::error!("Recycle Bin worker panicked");
                    }
                }
                if let Some(scan) = state.result.as_mut() {
                    let scan = Arc::make_mut(scan);
                    for moved in &result.moved {
                        for group in &mut scan.groups {
                            group.files.retain(|file| file.path != *moved);
                        }
                    }
                    scan.groups.retain(|group| group.files.len() > 1);
                }
                for path in &result.moved {
                    state.selected_paths.remove(path);
                }
                let moved_count = result.moved.len();
                let first_error = result.errors.first().map(|(_, error)| error.as_str());
                state.message = Some(match (moved_count, first_error) {
                    (0, Some(error)) => format!("No files were moved: {error}"),
                    (count, Some(error)) => {
                        format!("Moved {count} file(s) to Recycle Bin; one failure: {error}")
                    }
                    (count, None) => format!("Moved {count} file(s) to Recycle Bin."),
                });
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                state.recycle_running = false;
                state.recycle_receiver = None;
                if let Some(worker) = state.recycle_thread.take() {
                    if worker.join().is_err() {
                        tracing::error!("Recycle Bin worker panicked");
                    }
                }
                state.message = Some("Recycle Bin worker stopped unexpectedly.".to_owned());
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
}

fn render_duplicate_finder(
    ui: &mut Ui,
    state: &mut DuplicateState,
    disks: &[PhysicalDrive],
    config: &AppConfig,
    status_message: &mut String,
) {
    ui.add_space(12.0);
    ui.heading("Duplicate File Finder");
    ui.label(
        "Files are compared by size first, then SHA-256. Filesystem access remains read-only until you explicitly confirm a Recycle Bin operation.",
    );
    ui.add_space(8.0);

    ui.horizontal(|ui| {
        ui.label("Directory or volume");
        ui.text_edit_singleline(&mut state.root_input);
        if ui.button("Add").clicked() {
            let path = PathBuf::from(state.root_input.trim());
            if path.is_dir() {
                if !state.roots.contains(&path) {
                    state.roots.push(path);
                }
                state.root_input.clear();
                state.message = None;
            } else {
                state.message = Some(format!(
                    "Selected scan root is not an accessible directory: {}",
                    path.display()
                ));
            }
        }
        if ui.button("Add mounted volumes").clicked() {
            for volume in disks.iter().flat_map(|disk| &disk.volumes) {
                if let Some(mount_point) = volume.mount_point.as_ref() {
                    let path = PathBuf::from(mount_point);
                    if path.is_dir() && !state.roots.contains(&path) {
                        state.roots.push(path);
                    }
                }
            }
        }
    });

    let mut remove_root = None;
    for (index, root) in state.roots.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(root.display().to_string());
            if ui.button("Remove").clicked() {
                remove_root = Some(index);
            }
        });
    }
    if let Some(index) = remove_root {
        state.roots.remove(index);
    }

    ui.horizontal(|ui| {
        if state.worker_receiver.is_none() {
            if ui
                .add_enabled(
                    !state.roots.is_empty(),
                    egui::Button::new("Start duplicate scan"),
                )
                .clicked()
            {
                start_duplicate_scan(state, config.duplicate_hash_threads);
            }
        } else if ui.button("Cancel scan").clicked() {
            if let Some(cancel) = &state.cancel {
                cancel.store(true, Ordering::Relaxed);
                state.message = Some("Cancelling duplicate scan...".to_owned());
            }
        }
        if state.recycle_running {
            ui.spinner();
            ui.label("Revalidating files and moving confirmed copies...");
        }
        if let Some(progress) = &state.progress {
            ui.label(format!(
                "Examined {} · hashed {} · groups {} · errors {} · changed {} · system skipped {}",
                progress.files_examined,
                progress.files_checked,
                progress.groups_found,
                progress.errors,
                progress.skipped_changed_files,
                progress.skipped_system_files
            ));
        }
    });
    if let Some(progress) = &state.progress {
        if !progress.current_path.is_empty() && !progress.complete {
            ui.label(format!("Current path: {}", progress.current_path));
        }
    }
    if let Some(message) = &state.message {
        ui.label(message);
    }

    let Some(result) = state.result.clone() else {
        if state.worker_receiver.is_none() && state.progress.is_none() {
            ui.add_space(12.0);
            ui.label("Choose one or more accessible directories or mounted volumes to begin.");
        }
        return;
    };
    if result.cancelled {
        ui.label(
            "The scan was cancelled; partial results are not shown as a complete duplicate report.",
        );
        return;
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(format!(
            "{} confirmed content group(s)",
            result.groups.len()
        ));
        ui.label(format!("{} file(s) hashed", result.files_checked));
        ui.label(format!("{} access/change issue(s)", result.error_count));
        egui::ComboBox::from_id_salt("duplicate-sort")
            .selected_text("Sort: Size")
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.sort, DuplicateSort::Size, "Size");
                ui.selectable_value(&mut state.sort, DuplicateSort::Copies, "Copies");
                ui.selectable_value(&mut state.sort, DuplicateSort::Path, "Path");
            });
    });
    let mut groups = result.groups.iter().collect::<Vec<_>>();
    match state.sort {
        DuplicateSort::Size => groups.sort_by_key(|group| std::cmp::Reverse(group.size_bytes)),
        DuplicateSort::Copies => groups.sort_by_key(|group| std::cmp::Reverse(group.files.len())),
        DuplicateSort::Path => groups.sort_by_key(|group| {
            group
                .files
                .first()
                .map(|file| file.path.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        }),
    }
    let mut selected_count = 0usize;
    let mut unsafe_group_selected = false;
    egui::ScrollArea::vertical()
        .max_height(420.0)
        .show(ui, |ui| {
            for (index, group) in groups.iter().enumerate() {
                let selected_in_group = group
                    .files
                    .iter()
                    .filter(|file| state.selected_paths.contains(&file.path))
                    .count();
                selected_count += selected_in_group;
                if selected_in_group >= group.files.len() {
                    unsafe_group_selected = true;
                }
                ui.collapsing(
                    format!(
                        "Group {} · {} copies · {} each · {} listed · potential savings {}",
                        index + 1,
                        group.files.len(),
                        format_bytes(group.size_bytes),
                        format_bytes(group.total_listed_bytes),
                        group
                            .potential_savings_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "Unknown (file identity unavailable)".to_owned())
                    ),
                    |ui| {
                        ui.monospace(format!("SHA-256  {}", group.sha256));
                        for file in &group.files {
                            ui.horizontal_wrapped(|ui| {
                                let mut selected = state.selected_paths.contains(&file.path);
                                if ui.checkbox(&mut selected, "").changed() {
                                    if selected {
                                        state.selected_paths.insert(file.path.clone());
                                    } else {
                                        state.selected_paths.remove(&file.path);
                                    }
                                }
                                ui.label(file.path.display().to_string());
                                ui.label(format_bytes(file.size_bytes));
                                if ui.button("Open location").clicked() {
                                    if let Err(error) = si_windows::open_location(&file.path) {
                                        state.message =
                                            Some(format!("Could not open file location: {error}"));
                                    }
                                }
                            });
                        }
                    },
                );
            }
        });
    if groups.is_empty() {
        ui.label("No independent duplicate-content groups were confirmed.");
    }
    if unsafe_group_selected {
        ui.colored_label(
            Color32::YELLOW,
            "Keep at least one file in every duplicate group; selecting every copy is not allowed.",
        );
    }
    if selected_count > 0
        && ui
            .add_enabled(
                !unsafe_group_selected && !state.recycle_running,
                egui::Button::new("Review selected for Recycle Bin"),
            )
            .clicked()
    {
        match build_recycle_requests(&groups, &state.selected_paths) {
            Ok(requests) if !requests.is_empty() => state.confirmation = Some(requests),
            Ok(_) => state.message = Some("Select files to review.".to_owned()),
            Err(error) => state.message = Some(error),
        }
    }

    if let Some(requests) = state.confirmation.as_ref() {
        let total_size = requests.iter().fold(0u64, |total, request| {
            total.saturating_add(request.target.size_bytes)
        });
        let paths = requests
            .iter()
            .map(|request| request.target.path.display().to_string())
            .collect::<Vec<_>>();
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("Confirm Recycle Bin operation")
            .collapsible(false)
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label(format!(
                    "Move {} selected file(s), totaling {}, to the Windows Recycle Bin?",
                    requests.len(),
                    format_bytes(total_size)
                ));
                ui.label("Each file will be rechecked by identity, size, and SHA-256. At least one independent verified copy must remain.");
                egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                    for path in &paths {
                        ui.monospace(path);
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("Move to Recycle Bin").clicked() {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            if let Some(requests) = state.confirmation.take() {
                start_recycle_operation(state, requests);
            }
        } else if cancel {
            state.confirmation = None;
        }
    }
    if result.error_count > 0 {
        ui.collapsing("Scan issues", |ui| {
            for issue in result.issues.iter().take(100) {
                ui.label(format!("{}: {}", issue.path.display(), issue.explanation));
            }
            if result.issues.len() > 100 {
                ui.label(format!(
                    "Showing the first 100 of {} recorded issues.",
                    result.issues.len()
                ));
            }
        });
    }
    if let Some(message) = &state.message {
        *status_message = message.clone();
    }
}

fn start_duplicate_scan(state: &mut DuplicateState, hash_threads: u8) {
    let roots = state.roots.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let (sender, receiver) = mpsc::sync_channel(1);
    let (progress_sender, progress_receiver) = mpsc::sync_channel(1);
    let worker_thread = thread::spawn(move || {
        let result = find_duplicates_with_io_threads(
            &roots,
            worker_cancel,
            progress_sender,
            si_windows::open_read_only_no_follow,
            si_windows::file_identity,
            usize::from(hash_threads),
        );
        let _ = sender.send(result.map_err(|error| error.to_string()));
    });
    state.worker_thread = Some(worker_thread);
    state.progress_receiver = Some(progress_receiver);
    state.worker_receiver = Some(receiver);
    state.cancel = Some(cancel);
    state.progress = Some(DuplicateScanProgress::default());
    state.result = None;
    state.selected_paths.clear();
    state.message = Some("Duplicate scan started.".to_owned());
}

fn build_recycle_requests(
    groups: &[&si_scanner::DuplicateGroup],
    selected_paths: &HashSet<PathBuf>,
) -> Result<Vec<RecycleRequest>, String> {
    let mut requests = Vec::new();
    for group in groups {
        let selected = group
            .files
            .iter()
            .filter(|file| selected_paths.contains(&file.path))
            .collect::<Vec<_>>();
        if selected.is_empty() {
            continue;
        }
        let retained = group
            .files
            .iter()
            .filter(|file| !selected_paths.contains(&file.path))
            .cloned()
            .collect::<Vec<_>>();
        if retained.is_empty() {
            return Err(
                "At least one file from each duplicate group must remain selected.".to_owned(),
            );
        }
        for target in selected {
            if target.file_identity.is_none()
                || !retained.iter().any(|file| {
                    file.file_identity.is_some() && file.file_identity != target.file_identity
                })
            {
                return Err(format!(
                    "Cannot safely recycle {} because independent file identity could not be verified.",
                    target.path.display()
                ));
            }
            requests.push(RecycleRequest {
                target: target.clone(),
                retained: retained.clone(),
            });
        }
    }
    Ok(requests)
}

fn start_recycle_operation(state: &mut DuplicateState, requests: Vec<RecycleRequest>) {
    if state.recycle_running {
        return;
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker_thread = thread::spawn(move || {
        let mut result = RecycleResult {
            moved: Vec::new(),
            errors: Vec::new(),
        };
        for request in requests {
            let target = recycle_candidate(&request.target);
            let retained = request
                .retained
                .iter()
                .map(recycle_candidate)
                .collect::<Vec<_>>();
            match si_windows::move_verified_duplicate_to_recycle_bin(&target, &retained, true) {
                Ok(()) => result.moved.push(request.target.path),
                Err(error) => result.errors.push((request.target.path, error.to_string())),
            }
        }
        let _ = sender.send(result);
    });
    state.recycle_thread = Some(worker_thread);
    state.recycle_receiver = Some(receiver);
    state.recycle_running = true;
}

fn recycle_candidate(file: &DuplicateFile) -> si_windows::RecycleCandidate {
    si_windows::RecycleCandidate {
        path: file.path.clone(),
        size_bytes: file.size_bytes,
        sha256: file.sha256.clone(),
        file_identity: file.file_identity.clone(),
    }
}

fn render_performance_monitor(
    ui: &mut Ui,
    disks: &[PhysicalDrive],
    config: &mut AppConfig,
    performance: &mut PerformanceState,
) {
    ui.add_space(12.0);
    ui.heading("Performance Monitor");
    ui.label(
        "Live physical-disk activity collected through the Windows disk performance interface.",
    );
    ui.add_space(8.0);

    ui.horizontal_wrapped(|ui| {
        if ui.button("Refresh disks").clicked() {
            if let Err(mpsc::TrySendError::Full(_)) = performance.refresh_sender.try_send(()) {
                performance.history_error = Some("Disk refresh is already pending.".to_owned());
            }
        }
        if ui
            .toggle_value(&mut performance.graph_paused, "Pause graph updates")
            .changed()
        {
            performance.history_key = None;
        }
        ui.label("Sampling interval");
        ui.add(egui::Slider::new(&mut config.monitoring_interval_ms, 500..=60_000).suffix(" ms"));
        ui.label("Disk");
        let current_label = performance
            .selected_disk
            .as_deref()
            .and_then(|id| disks.iter().find(|disk| disk.id == id))
            .map(|disk| disk.name.as_str())
            .unwrap_or("Select a disk");
        egui::ComboBox::from_id_salt("performance-disk")
            .selected_text(current_label)
            .show_ui(ui, |ui| {
                for disk in disks {
                    ui.selectable_value(
                        &mut performance.selected_disk,
                        Some(disk.id.clone()),
                        &disk.name,
                    );
                }
            });
        ui.label("History");
        egui::ComboBox::from_id_salt("performance-range")
            .selected_text(performance.range.label())
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut performance.range,
                    PerformanceRange::FiveMinutes,
                    PerformanceRange::FiveMinutes.label(),
                );
                ui.selectable_value(
                    &mut performance.range,
                    PerformanceRange::OneHour,
                    PerformanceRange::OneHour.label(),
                );
                ui.selectable_value(
                    &mut performance.range,
                    PerformanceRange::OneDay,
                    PerformanceRange::OneDay.label(),
                );
            });
    });

    if disks.is_empty() {
        ui.add_space(12.0);
        ui.label("No physical disks are currently available.");
        return;
    }

    if performance.selected_disk.is_none() {
        performance.selected_disk = disks.first().map(|disk| disk.id.clone());
    }
    if let Some(selected_disk) = performance.selected_disk.clone() {
        if disks.iter().any(|disk| disk.id == selected_disk) && !performance.graph_paused {
            performance.request_history(&selected_disk);
        }
    }

    ui.add_space(12.0);
    ui.horizontal_wrapped(|ui| {
        for disk in disks {
            let sample = performance.live_samples.get(&disk.id);
            egui::Frame::group(ui.style())
                .fill(ui.visuals().faint_bg_color)
                .inner_margin(12.0)
                .rounding(8.0)
                .show(ui, |ui| {
                    ui.set_min_width(215.0);
                    ui.label(RichText::new(&disk.name).strong());
                    ui.label(format!(
                        "Read: {}",
                        format_performance_rate(
                            sample.and_then(|sample| sample.read_bytes_per_second)
                        )
                    ));
                    ui.label(format!(
                        "Write: {}",
                        format_performance_rate(
                            sample.and_then(|sample| sample.write_bytes_per_second)
                        )
                    ));
                    ui.label(format!(
                        "IOPS: {}",
                        format_optional_metric(
                            sample.and_then(|sample| sample.total_iops),
                            "ops/s"
                        )
                    ));
                    ui.label(format!(
                        "Active: {}",
                        format_optional_metric(
                            sample.and_then(|sample| sample.active_time_percent),
                            "%"
                        )
                    ));
                    ui.label(format!(
                        "Response: {}",
                        format_optional_metric(
                            sample.and_then(|sample| sample.average_response_time_ms),
                            "ms"
                        )
                    ));
                    if let Some(error) = sample.and_then(|sample| sample.error.as_deref()) {
                        ui.colored_label(ui.visuals().warn_fg_color, error);
                    }
                });
        }
    });

    let Some(selected_disk) = performance
        .selected_disk
        .as_deref()
        .and_then(|id| disks.iter().find(|disk| disk.id == id))
    else {
        ui.label("Select a detected physical disk to view its history.");
        return;
    };

    ui.add_space(12.0);
    ui.heading(format!("{} history", selected_disk.name));
    if let Some(error) = &performance.history_error {
        ui.colored_label(ui.visuals().warn_fg_color, error);
    }
    if performance.history.is_empty() {
        ui.label("No persisted samples are available for this time range yet.");
    } else {
        let points = |value: fn(&DiskPerformanceSample) -> Option<f64>| {
            let first = performance.history.first().map(|sample| sample.sampled_at);
            PlotPoints::from_iter(performance.history.iter().filter_map(|sample| {
                let elapsed = sample
                    .sampled_at
                    .signed_duration_since(first?)
                    .num_milliseconds() as f64
                    / 1_000.0;
                Some([elapsed, value(sample)?])
            }))
        };
        Plot::new("performance-throughput")
            .height(220.0)
            .legend(egui_plot::Legend::default())
            .show(ui, |plot_ui| {
                plot_ui.line(
                    Line::new(points(|sample| {
                        sample
                            .read_bytes_per_second
                            .map(|value| value / 1_048_576.0)
                    }))
                    .name("Read MB/s"),
                );
                plot_ui.line(
                    Line::new(points(|sample| {
                        sample
                            .write_bytes_per_second
                            .map(|value| value / 1_048_576.0)
                    }))
                    .name("Write MB/s"),
                );
            });
        Plot::new("performance-iops")
            .height(200.0)
            .legend(egui_plot::Legend::default())
            .show(ui, |plot_ui| {
                plot_ui.line(Line::new(points(|sample| sample.read_iops)).name("Read IOPS"));
                plot_ui.line(Line::new(points(|sample| sample.write_iops)).name("Write IOPS"));
            });
        Plot::new("performance-latency")
            .height(200.0)
            .legend(egui_plot::Legend::default())
            .show(ui, |plot_ui| {
                plot_ui
                    .line(Line::new(points(|sample| sample.read_response_time_ms)).name("Read ms"));
                plot_ui.line(
                    Line::new(points(|sample| sample.write_response_time_ms)).name("Write ms"),
                );
                plot_ui.line(
                    Line::new(points(|sample| sample.average_response_time_ms)).name("Average ms"),
                );
            });
    }
}

fn format_performance_rate(bytes_per_second: Option<f64>) -> String {
    bytes_per_second
        .map(|value| format!("{:.2} MB/s", value / 1_048_576.0))
        .unwrap_or_else(|| "Unavailable".to_owned())
}

fn format_optional_metric(value: Option<f64>, unit: &str) -> String {
    value
        .map(|value| format!("{value:.2} {unit}"))
        .unwrap_or_else(|| "Unavailable".to_owned())
}

fn overview_card(ui: &mut Ui, title: &str, value: &str, detail: &str) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .inner_margin(16.0)
        .rounding(8.0)
        .show(ui, |ui| {
            ui.set_min_size(egui::vec2(260.0, 150.0));
            ui.label(
                RichText::new(title)
                    .small()
                    .color(Color32::from_rgb(126, 145, 168)),
            );
            ui.add_space(12.0);
            ui.label(RichText::new(value).size(20.0).strong());
            ui.add_space(8.0);
            ui.label(detail);
        });
}

fn physical_disk_card(ui: &mut Ui, disk: &PhysicalDrive, selected_disk: &mut Option<String>) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .inner_margin(12.0)
        .rounding(8.0)
        .show(ui, |ui| {
            ui.set_min_size(egui::vec2(260.0, 180.0));
            ui.label(RichText::new(&disk.name).size(18.0).strong());
            ui.label(format!("Interface: {}", disk.interface));
            ui.label(format!(
                "Capacity: {}",
                disk.capacity_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "Unavailable".to_owned())
            ));
            ui.label(format!(
                "Health: {}",
                match disk.health {
                    HealthStatus::Healthy => "Healthy",
                    HealthStatus::Warning => "Warning",
                    HealthStatus::Critical => "Critical",
                    HealthStatus::Unknown => "Health unavailable",
                    HealthStatus::Unsupported => "Unsupported",
                }
            ));

            ui.add_space(4.0);
            ui.label(format!("Volumes: {}", disk.volumes.len()));
            ui.add_space(8.0);
            if ui.button(format!("View {}", disk.name)).clicked() {
                *selected_disk = Some(disk.id.clone());
            }
        });
}

fn volume_row(ui: &mut Ui, volume: &si_core::models::Volume) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .inner_margin(10.0)
        .rounding(6.0)
        .show(ui, |ui| {
            ui.label(
                RichText::new(
                    volume
                        .mount_point
                        .as_deref()
                        .or(volume.label.as_deref())
                        .unwrap_or("Unassigned volume"),
                )
                .strong(),
            );
            ui.horizontal(|ui| {
                ui.label(format!(
                    "Filesystem: {}",
                    volume.filesystem.as_deref().unwrap_or("Unavailable")
                ));
                ui.label(format!(
                    "Removable: {}",
                    if volume.removable { "Yes" } else { "No" }
                ));
            });

            let total = volume.capacity_bytes.unwrap_or(0);
            let used = volume.used_bytes.unwrap_or(0);
            ui.label(format!(
                "Capacity: {}",
                volume
                    .capacity_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "Unavailable".to_owned())
            ));
            ui.label(format!(
                "Used: {}  Free: {}",
                volume
                    .used_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "Unavailable".to_owned()),
                volume
                    .free_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "Unavailable".to_owned())
            ));

            if total > 0 {
                let fraction = (used as f64 / total as f64).clamp(0.0, 1.0);
                ui.add(
                    egui::ProgressBar::new(fraction as f32)
                        .show_percentage()
                        .text("Used capacity"),
                );
            }
        });
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

fn poll_analyzer(analyzer: &mut AnalyzerState, database: &Database) {
    let Some(receiver) = analyzer.thread_rx.as_ref() else {
        return;
    };
    let mut messages = Vec::new();
    let mut disconnected = false;
    loop {
        match receiver.try_recv() {
            Ok(message) => messages.push(message),
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                disconnected = true;
                break;
            }
        }
    }
    for message in messages {
        match message {
            AnalyzerThreadMessage::Progress(progress) => {
                analyzer.progress = Some(progress);
            }
            AnalyzerThreadMessage::Complete(result) => {
                analyzer.cancel = None;
                analyzer.thread_rx = None;
                if let Some(worker) = analyzer.worker_thread.take() {
                    if worker.join().is_err() {
                        tracing::error!("storage analyzer worker panicked");
                    }
                }
                match result {
                    Ok(summary) => {
                        let root = summary.root.clone();
                        analyzer.current_directory = Some(root);
                        analyzer.selected_path = None;
                        analyzer.error = None;
                        if let Some(id) = analyzer.scan_id.as_deref() {
                            let status = if summary.cancelled {
                                "cancelled"
                            } else if summary.error_count > 0 {
                                "completed_with_errors"
                            } else {
                                "completed"
                            };
                            if let Err(error) = database.update_scan(
                                id,
                                &ScanUpdate {
                                    status: status.to_owned(),
                                    files_processed: summary.file_count,
                                    directories_processed: summary.directory_count,
                                    total_size: summary.total_size,
                                    error_count: summary.error_count,
                                    elapsed_ms: summary.elapsed_ms,
                                },
                                true,
                            ) {
                                analyzer.error =
                                    Some(format!("Could not save scan results: {error}"));
                                tracing::error!(%error, "failed to save scan results");
                            }
                        }
                        analyzer.summary = Some(Arc::new(summary));
                        refresh_analyzer_history(analyzer, database);
                    }
                    Err(error) => {
                        tracing::error!(%error, "storage scan failed");
                        analyzer.error = Some(format!("Storage scan failed: {error}"));
                        if let Some(id) = analyzer.scan_id.as_deref() {
                            if let Err(database_error) = database.update_scan(
                                id,
                                &ScanUpdate {
                                    status: "failed".to_owned(),
                                    files_processed: 0,
                                    directories_processed: 0,
                                    total_size: 0,
                                    error_count: 1,
                                    elapsed_ms: 0,
                                },
                                true,
                            ) {
                                tracing::error!(
                                    %database_error,
                                    "failed to record storage scan failure"
                                );
                                analyzer.error = Some(format!(
                                    "Storage scan failed: {error}; could not save failure status: {database_error}"
                                ));
                            }
                        }
                        refresh_analyzer_history(analyzer, database);
                    }
                }
            }
        }
    }
    if disconnected && analyzer.thread_rx.is_some() {
        analyzer.thread_rx = None;
        analyzer.cancel = None;
        analyzer.error = Some("Storage analyzer worker stopped unexpectedly.".to_owned());
        if let Some(worker) = analyzer.worker_thread.take() {
            if worker.join().is_err() {
                tracing::error!("storage analyzer worker panicked");
            }
        }
    }
}

#[derive(Clone)]
struct TreemapItem {
    path: PathBuf,
    name: String,
    size: u64,
    is_directory: bool,
    extension: Option<String>,
    modified_unix_seconds: Option<i64>,
}

fn render_storage_analyzer(
    ui: &mut Ui,
    analyzer: &mut AnalyzerState,
    database: &Database,
    status_message: &mut String,
) {
    ui.heading("Storage Analyzer");
    if let Some(error) = &analyzer.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    ui.add_space(8.0);

    ui.horizontal(|ui| {
        ui.label("Root:");
        ui.add_sized(
            [320.0, 28.0],
            egui::TextEdit::singleline(&mut analyzer.root_input),
        );
        let scanning = analyzer.thread_rx.is_some();
        if ui
            .add_enabled(!scanning, egui::Button::new("Start scan"))
            .clicked()
        {
            start_storage_scan(analyzer, database, status_message);
        }
        if ui
            .add_enabled(scanning, egui::Button::new("Cancel"))
            .clicked()
        {
            if let Some(cancel) = &analyzer.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            *status_message = "Cancelling scan".to_owned();
        }
    });

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.selectable_value(&mut analyzer.view, AnalyzerView::Treemap, "Treemap");
        ui.selectable_value(
            &mut analyzer.view,
            AnalyzerView::LargestFiles,
            "Largest files",
        );
        ui.selectable_value(
            &mut analyzer.view,
            AnalyzerView::LargestFolders,
            "Largest folders",
        );
        ui.selectable_value(&mut analyzer.view, AnalyzerView::FileTypes, "File types");
        ui.selectable_value(&mut analyzer.view, AnalyzerView::History, "History");
    });

    if let Some(progress) = &analyzer.progress {
        ui.add_space(8.0);
        ui.label(format!(
            "{} files / {} directories / {} errors",
            progress.files_processed, progress.directories_processed, progress.errors
        ));
        ui.label(progress.current_path.as_str());
        ui.label(format!("Elapsed: {}", format_duration(progress.elapsed_ms)));
        ui.add(egui::ProgressBar::new(0.0).animate(true).text("Scanning"));
    }

    let Some(summary) = analyzer.summary.clone() else {
        ui.add_space(16.0);
        ui.label("Select a drive or folder and start a live scan.");
        return;
    };

    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        overview_card(
            ui,
            "TOTAL SIZE",
            &format_bytes(summary.total_size),
            "All discovered file data",
        );
        overview_card(
            ui,
            "FILES",
            &summary.file_count.to_string(),
            "Regular file entries",
        );
        overview_card(
            ui,
            "DIRECTORIES",
            &summary.directory_count.to_string(),
            "Traversed directories",
        );
        overview_card(
            ui,
            "DURATION",
            &format_duration(summary.elapsed_ms),
            &format!("{} encountered errors", summary.error_count),
        );
    });

    match analyzer.view {
        AnalyzerView::Treemap => {
            render_analyzer_treemap(ui, analyzer, &summary);
        }
        AnalyzerView::LargestFiles => {
            render_largest_files(ui, analyzer, &summary);
        }
        AnalyzerView::LargestFolders => {
            render_largest_folders(ui, &summary);
        }
        AnalyzerView::FileTypes => {
            render_file_types(ui, analyzer, &summary);
        }
        AnalyzerView::History => {
            render_scan_history(ui, analyzer, database);
        }
    }
}

fn start_storage_scan(
    analyzer: &mut AnalyzerState,
    database: &Database,
    status_message: &mut String,
) {
    let root = analyzer.root_input.trim().trim_matches('"');
    if root.is_empty() {
        *status_message = "Enter a folder or drive first".to_owned();
        return;
    }
    let root_path = PathBuf::from(root);
    if !root_path.exists() {
        *status_message = "The selected scan root is unavailable".to_owned();
        return;
    }

    let id = format!(
        "scan-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or_default()
    );
    if let Err(error) = database.create_scan(&id, &root_path) {
        *status_message = format!("Could not create scan history: {error}");
        tracing::error!(%error, "failed to create scan history");
        return;
    }
    analyzer.error = None;
    refresh_analyzer_history(analyzer, database);
    analyzer.scan_id = Some(id);
    analyzer.summary = None;
    analyzer.treemap_cache = None;
    analyzer.largest_files_cache = None;
    analyzer.progress = None;
    analyzer.current_directory = None;
    analyzer.selected_path = None;

    let cancel = Arc::new(AtomicBool::new(false));
    analyzer.cancel = Some(cancel.clone());
    let (tx, rx) = mpsc::sync_channel(16);
    analyzer.thread_rx = Some(rx);
    let worker_thread = thread::spawn(move || {
        let (progress_tx, progress_rx) = mpsc::sync_channel::<ScanProgress>(1);
        let result_tx = tx.clone();
        let forwarder = thread::spawn(move || {
            while let Ok(progress) = progress_rx.recv() {
                if result_tx
                    .send(AnalyzerThreadMessage::Progress(progress))
                    .is_err()
                {
                    break;
                }
            }
        });
        let result =
            scan_with_progress(&root_path, cancel, progress_tx).map_err(|error| error.to_string());
        let _ = tx.send(AnalyzerThreadMessage::Complete(result));
        let _ = forwarder.join();
    });
    analyzer.worker_thread = Some(worker_thread);
    *status_message = "Starting scan".to_owned();
}

fn refresh_analyzer_history(analyzer: &mut AnalyzerState, database: &Database) {
    match database.list_scans() {
        Ok(history) => analyzer.history = history,
        Err(error) => {
            analyzer.error = Some(format!("Could not refresh scan history: {error}"));
            tracing::error!(%error, "failed to refresh scan history");
        }
    }
}

fn render_analyzer_treemap(ui: &mut Ui, analyzer: &mut AnalyzerState, summary: &ScanSummary) {
    let root = summary.root.clone();
    let current = analyzer
        .current_directory
        .clone()
        .unwrap_or_else(|| root.clone());

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if ui.button("Root").clicked() {
            analyzer.current_directory = Some(root.clone());
            analyzer.selected_path = None;
        }
        let mut ancestor = current.as_path();
        let mut parts = Vec::new();
        while ancestor.starts_with(&root) {
            parts.push(ancestor.to_path_buf());
            if ancestor == root {
                break;
            }
            let Some(parent) = ancestor.parent() else {
                break;
            };
            ancestor = parent;
        }
        parts.reverse();
        for part in parts {
            if ui.button(">").clicked() {
                analyzer.current_directory = Some(part.clone());
                analyzer.selected_path = None;
            }
            if ui
                .button(
                    part.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("Root"),
                )
                .clicked()
            {
                analyzer.current_directory = Some(part);
                analyzer.selected_path = None;
            }
        }
    });

    ui.horizontal(|ui| {
        ui.label("Category:");
        egui::ComboBox::from_id_salt("analyzer-category")
            .selected_text(analyzer.category.clone())
            .show_ui(ui, |ui| {
                for category in [
                    "All",
                    "Images",
                    "Videos",
                    "Audio",
                    "Documents",
                    "Archives",
                    "Applications",
                    "Development",
                    "Other",
                    "No extension",
                ] {
                    ui.selectable_value(&mut analyzer.category, category.to_owned(), category);
                }
            });
        ui.label("Search:");
        ui.text_edit_singleline(&mut analyzer.search);
    });

    let search = analyzer.search.to_lowercase();
    let cache_is_current = analyzer.treemap_cache.as_ref().is_some_and(|cache| {
        cache.current_directory == current
            && cache.category == analyzer.category
            && cache.search == search
    });
    if !cache_is_current {
        analyzer.treemap_cache = Some(TreemapCache {
            current_directory: current.clone(),
            category: analyzer.category.clone(),
            search: search.clone(),
            items: treemap_items(&summary.entries, &current, &analyzer.category, &search),
        });
    }

    let items_empty = analyzer
        .treemap_cache
        .as_ref()
        .map_or(true, |cache| cache.items.is_empty());
    if items_empty {
        ui.add_space(16.0);
        ui.label("No items match the current directory, category, or search.");
        return;
    }

    let available = ui.available_size();
    let height = available.y.clamp(360.0, 520.0);
    let (_, rect) = ui.allocate_space(egui::vec2(available.x, height));
    if let Some(cache) = &analyzer.treemap_cache {
        render_treemap(
            ui,
            rect,
            &cache.items,
            &mut analyzer.current_directory,
            &mut analyzer.selected_path,
        );
    }

    if let Some(selected) = analyzer.selected_path.clone() {
        ui.add_space(8.0);
        ui.separator();
        if let Some(entry) = find_scan_entry(&summary.entries, &selected) {
            render_selected_entry(ui, entry);
        } else if let Some(folder) = summary
            .folders
            .iter()
            .find(|folder| folder.path == selected)
        {
            ui.heading(format!("Folder: {}", folder.name));
            ui.label(format!("Path: {}", folder.path.display()));
            ui.label(format!("Size: {}", format_bytes(folder.total_size)));
            ui.label(format!("Files: {}", folder.file_count));
            ui.label(format!("Subdirectories: {}", folder.directory_count));
        }
    }
}

fn treemap_items(
    entries: &[ScanEntry],
    current: &Path,
    category: &str,
    search: &str,
) -> Vec<TreemapItem> {
    let start = entries.partition_point(|entry| scan_entry_parent(entry) < current);
    let end = entries.partition_point(|entry| scan_entry_parent(entry) <= current);
    let mut matching_entries = entries[start..end]
        .iter()
        .filter(|entry| {
            category == "All" || classify_extension(entry.extension.as_deref()) == category
        })
        .filter(|entry| {
            search.is_empty()
                || entry.name.to_lowercase().contains(search)
                || entry.path.to_string_lossy().to_lowercase().contains(search)
        })
        .collect::<Vec<_>>();
    if matching_entries.len() > 500 {
        matching_entries
            .select_nth_unstable_by_key(499, |entry| std::cmp::Reverse(entry.size_bytes));
        matching_entries.truncate(500);
    }
    matching_entries.sort_by_key(|entry| std::cmp::Reverse(entry.size_bytes));
    matching_entries
        .into_iter()
        .map(|entry| TreemapItem {
            path: entry.path.clone(),
            name: entry.name.clone(),
            size: entry.size_bytes,
            is_directory: entry.is_directory,
            extension: entry.extension.clone(),
            modified_unix_seconds: entry.modified_unix_seconds,
        })
        .collect()
}

fn scan_entry_parent(entry: &ScanEntry) -> &Path {
    entry.path.parent().unwrap_or_else(|| Path::new(""))
}

fn find_scan_entry<'a>(entries: &'a [ScanEntry], path: &Path) -> Option<&'a ScanEntry> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let start = entries.partition_point(|entry| scan_entry_parent(entry) < parent);
    let end = entries.partition_point(|entry| scan_entry_parent(entry) <= parent);
    entries[start..end]
        .binary_search_by(|entry| entry.path.as_path().cmp(path))
        .ok()
        .map(|index| &entries[start + index])
}

fn render_treemap(
    ui: &mut Ui,
    rect: egui::Rect,
    items: &[TreemapItem],
    current_directory: &mut Option<PathBuf>,
    selected_path: &mut Option<PathBuf>,
) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, ui.visuals().extreme_bg_color);
    let total_size = items
        .iter()
        .map(|item| item.size)
        .fold(0u64, u64::saturating_add) as f64;
    let mut rectangles = Vec::new();
    squarify(items, rect.shrink(4.0), &mut rectangles);

    for (item, item_rect) in rectangles {
        let category = classify_extension(item.extension.as_deref());
        let color = treemap_category_color(category);
        let response = ui.allocate_rect(item_rect, egui::Sense::click());
        painter.rect_filled(item_rect, 3.0, color);
        if response.hovered() {
            painter.rect_stroke(item_rect, 3.0, egui::Stroke::new(2.0, Color32::WHITE));
        }
        if selected_path.as_ref() == Some(&item.path) {
            painter.rect_stroke(
                item_rect,
                3.0,
                egui::Stroke::new(3.0, Color32::from_rgb(88, 166, 255)),
            );
        }

        let label_width = item_rect.width();
        let label_height = item_rect.height();
        if label_width > 48.0 && label_height > 18.0 {
            let label = if label_width > 150.0 {
                format!("{}\n{}", item.name, format_bytes(item.size))
            } else {
                item.name.clone()
            };
            painter.text(
                item_rect.center_top() + egui::vec2(0.0, 8.0),
                egui::Align2::CENTER_TOP,
                label,
                egui::FontId::proportional(12.0),
                Color32::WHITE,
            );
        }

        let percentage = if total_size > 0.0 {
            item.size as f64 / total_size * 100.0
        } else {
            0.0
        };
        let modified = item
            .modified_unix_seconds
            .and_then(|seconds| {
                std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(seconds.max(0) as u64))
            })
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|_| item.modified_unix_seconds)
            .unwrap_or(item.modified_unix_seconds);
        let tooltip = format!(
            "{}\n{}\n{} ({:.1}% of view)\nType: {}\nModified: {}",
            item.name,
            item.path.display(),
            format_bytes(item.size),
            percentage,
            if item.is_directory {
                "Folder"
            } else {
                item.extension.as_deref().unwrap_or("Unknown")
            },
            modified
                .map(format_unix_timestamp)
                .unwrap_or_else(|| "Unavailable".to_owned())
        );
        let _ = response.clone().on_hover_text(tooltip);
        if response.clicked() {
            *selected_path = Some(item.path.clone());
        }
        if response.double_clicked() && item.is_directory {
            *current_directory = Some(item.path.clone());
            *selected_path = None;
        }
    }
}

fn squarify(items: &[TreemapItem], rect: egui::Rect, output: &mut Vec<(TreemapItem, egui::Rect)>) {
    if items.is_empty() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let mut remaining: Vec<TreemapItem> =
        items.iter().filter(|item| item.size > 0).cloned().collect();
    let mut rect = rect;

    while !remaining.is_empty() {
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            break;
        }
        let total: u64 = remaining.iter().map(|item| item.size).sum();
        if total == 0 {
            break;
        }

        let short_side = rect.width().min(rect.height());
        let mut strip = Vec::new();
        let mut strip_total = 0u64;
        let mut previous_worst = f32::MAX;
        let mut strip_index = 0;

        for (index, item) in remaining.iter().enumerate() {
            let candidate_total = strip_total + item.size;
            let candidate_worst = worst_aspect(
                &remaining[..=index],
                candidate_total,
                short_side,
                rect.area(),
                total,
            );
            if strip.is_empty() || candidate_worst <= previous_worst {
                strip.push(item.clone());
                strip_total = candidate_total;
                previous_worst = candidate_worst;
                strip_index = index + 1;
            } else {
                break;
            }
        }
        if strip.is_empty() {
            strip.push(remaining.remove(0));
            strip_total = strip[0].size;
        } else {
            remaining.drain(..strip_index);
        }

        let vertical = rect.width() >= rect.height();
        let strip_area_ratio = strip_total as f32 / total as f32;
        if vertical {
            let strip_width = rect.width() * strip_area_ratio;
            let strip_rect =
                egui::Rect::from_min_size(rect.min, egui::vec2(strip_width, rect.height()));
            lay_out_strip(&strip, strip_rect, true, output);
            rect = egui::Rect::from_min_size(
                rect.left_top() + egui::vec2(strip_width, 0.0),
                egui::vec2((rect.width() - strip_width).max(0.0), rect.height()),
            );
        } else {
            let strip_height = rect.height() * strip_area_ratio;
            let strip_rect =
                egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), strip_height));
            lay_out_strip(&strip, strip_rect, false, output);
            rect = egui::Rect::from_min_size(
                rect.left_top() + egui::vec2(0.0, strip_height),
                egui::vec2(rect.width(), (rect.height() - strip_height).max(0.0)),
            );
        }
    }
}

fn worst_aspect(
    items: &[TreemapItem],
    strip_total: u64,
    short_side: f32,
    parent_area: f32,
    remaining_total: u64,
) -> f32 {
    if strip_total == 0 || remaining_total == 0 {
        return f32::MAX;
    }
    let strip_area = parent_area * strip_total as f32 / remaining_total as f32;
    let thickness = strip_area / short_side;
    let mut worst = 0.0f32;
    for item in items {
        let item_area = parent_area * item.size as f32 / remaining_total as f32;
        let item_length = item_area / thickness.max(0.001);
        let ratio = (thickness / item_length.max(0.001)).max(item_length / thickness.max(0.001));
        worst = worst.max(ratio);
    }
    worst
}

fn lay_out_strip(
    strip: &[TreemapItem],
    rect: egui::Rect,
    vertical: bool,
    output: &mut Vec<(TreemapItem, egui::Rect)>,
) {
    let total: u64 = strip.iter().map(|item| item.size).sum();
    if total == 0 {
        return;
    }
    let mut offset = 0.0f32;
    for item in strip {
        let fraction = item.size as f32 / total as f32;
        let item_rect = if vertical {
            let height = rect.height() * fraction;
            egui::Rect::from_min_size(
                rect.left_top() + egui::vec2(0.0, offset),
                egui::vec2(rect.width(), height),
            )
        } else {
            let width = rect.width() * fraction;
            egui::Rect::from_min_size(
                rect.left_top() + egui::vec2(offset, 0.0),
                egui::vec2(width, rect.height()),
            )
        };
        output.push((item.clone(), item_rect));
        if vertical {
            offset += item_rect.height();
        } else {
            offset += item_rect.width();
        }
    }
}

fn treemap_category_color(category: &str) -> Color32 {
    match category {
        "Images" => Color32::from_rgb(70, 168, 118),
        "Videos" => Color32::from_rgb(178, 78, 94),
        "Audio" => Color32::from_rgb(168, 112, 62),
        "Documents" => Color32::from_rgb(65, 125, 185),
        "Archives" => Color32::from_rgb(134, 96, 180),
        "Applications" => Color32::from_rgb(190, 152, 72),
        "Development" => Color32::from_rgb(55, 145, 145),
        "No extension" => Color32::from_rgb(100, 108, 118),
        _ => Color32::from_rgb(92, 98, 112),
    }
}

fn format_unix_timestamp(seconds: i64) -> String {
    std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(seconds.max(0) as u64))
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|_| {
            let datetime = chrono::DateTime::<chrono::Utc>::from(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds.max(0) as u64),
            );
            datetime.format("%Y-%m-%d %H:%M").to_string()
        })
        .unwrap_or_else(|| "Unavailable".to_owned())
}

fn render_selected_entry(ui: &mut Ui, entry: &ScanEntry) {
    ui.heading(format!("Item: {}", entry.name));
    ui.label(format!("Path: {}", entry.path.display()));
    ui.label(format!("Size: {}", format_bytes(entry.size_bytes)));
    ui.label(format!(
        "Type: {}",
        if entry.is_directory {
            "Folder".to_owned()
        } else {
            classify_extension(entry.extension.as_deref()).to_owned()
        }
    ));
    ui.label(format!(
        "Last modified: {}",
        entry
            .modified_unix_seconds
            .map(format_unix_timestamp)
            .unwrap_or_else(|| "Unavailable".to_owned())
    ));
}

fn render_largest_files(ui: &mut Ui, analyzer: &mut AnalyzerState, summary: &ScanSummary) {
    ui.add_space(8.0);
    ui.label("Search:");
    ui.text_edit_singleline(&mut analyzer.search);
    let search = analyzer.search.to_lowercase();
    if analyzer
        .largest_files_cache
        .as_ref()
        .map_or(true, |cache| cache.search != search)
    {
        let mut files: Vec<&ScanEntry> = summary
            .entries
            .iter()
            .filter(|entry| !entry.is_directory)
            .filter(|entry| {
                search.is_empty()
                    || entry.name.to_lowercase().contains(&search)
                    || entry
                        .path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&search)
            })
            .collect();
        if files.len() > 500 {
            files.select_nth_unstable_by_key(499, |entry| std::cmp::Reverse(entry.size_bytes));
            files.truncate(500);
        }
        files.sort_by_key(|entry| std::cmp::Reverse(entry.size_bytes));
        analyzer.largest_files_cache = Some(LargestFilesCache {
            search,
            entries: files.into_iter().cloned().collect(),
        });
    }
    let files = &analyzer
        .largest_files_cache
        .as_ref()
        .expect("largest-file cache was initialized")
        .entries;
    egui::Grid::new("largest-files")
        .striped(true)
        .min_col_width(100.0)
        .show(ui, |ui| {
            ui.strong("Filename");
            ui.strong("Size");
            ui.strong("Extension");
            ui.strong("Modified");
            ui.strong("");
            ui.end_row();
            for entry in files {
                ui.label(&entry.name);
                ui.label(format_bytes(entry.size_bytes));
                ui.label(entry.extension.as_deref().unwrap_or("-"));
                ui.label(
                    entry
                        .modified_unix_seconds
                        .map(format_unix_timestamp)
                        .unwrap_or_else(|| "Unavailable".to_owned()),
                );
                if ui.button("Open location").clicked() {
                    if let Err(error) = si_windows::open_location(&entry.path) {
                        tracing::error!(%error, "failed to open file location");
                        ui.label(format!("Could not open location: {error}"));
                    }
                }
                ui.end_row();
            }
        });
}

fn render_largest_folders(ui: &mut Ui, summary: &ScanSummary) {
    ui.add_space(8.0);
    egui::Grid::new("largest-folders")
        .striped(true)
        .min_col_width(100.0)
        .show(ui, |ui| {
            ui.strong("Folder");
            ui.strong("Size");
            ui.strong("Files");
            ui.strong("Subdirectories");
            ui.strong("");
            ui.end_row();
            for folder in summary
                .folders
                .iter()
                .filter(|folder| folder.path != summary.root)
                .take(200)
            {
                ui.label(&folder.name);
                ui.label(format_bytes(folder.total_size));
                ui.label(folder.file_count.to_string());
                ui.label(folder.directory_count.to_string());
                if ui.button("Open location").clicked() {
                    if let Err(error) = si_windows::open_location(&folder.path) {
                        tracing::error!(%error, "failed to open folder location");
                    }
                }
                ui.end_row();
            }
        });
}

fn render_file_types(ui: &mut Ui, analyzer: &mut AnalyzerState, summary: &ScanSummary) {
    ui.add_space(8.0);
    let mut totals: std::collections::BTreeMap<String, (u64, u64)> =
        std::collections::BTreeMap::new();
    for entry in summary.entries.iter().filter(|entry| !entry.is_directory) {
        let category = classify_extension(entry.extension.as_deref()).to_owned();
        let record = totals.entry(category).or_insert((0, 0));
        record.0 += entry.size_bytes;
        record.1 += 1;
    }
    let mut totals: Vec<(String, u64, u64)> = totals
        .into_iter()
        .map(|(category, (size, count))| (category, size, count))
        .collect();
    totals.sort_by_key(|total| std::cmp::Reverse(total.1));

    egui::Grid::new("file-types")
        .striped(true)
        .min_col_width(120.0)
        .show(ui, |ui| {
            ui.strong("Category");
            ui.strong("Size");
            ui.strong("Files");
            ui.strong("Share");
            ui.strong("");
            ui.end_row();
            for (category, size, count) in totals {
                let share = if summary.total_size > 0 {
                    size as f64 / summary.total_size as f64 * 100.0
                } else {
                    0.0
                };
                ui.label(&category);
                ui.label(format_bytes(size));
                ui.label(count.to_string());
                ui.label(format!("{share:.1}%"));
                if ui.button("Filter Treemap").clicked() {
                    analyzer.category = category;
                    analyzer.view = AnalyzerView::Treemap;
                }
                ui.end_row();
            }
        });
}

fn render_scan_history(ui: &mut Ui, analyzer: &mut AnalyzerState, database: &Database) {
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label("Historical sessions are retained summaries, not live filesystem snapshots.");
        if ui.button("Remove older than 30 days").clicked() {
            match database.delete_old_scans(30) {
                Ok(count) => {
                    tracing::info!(count, "removed old scan history");
                    analyzer.error = None;
                    refresh_analyzer_history(analyzer, database);
                }
                Err(error) => {
                    analyzer.error = Some(format!("Could not remove old scan history: {error}"));
                    tracing::error!(%error, "failed to remove old scans");
                }
            }
        }
    });
    egui::Grid::new("scan-history")
        .striped(true)
        .min_col_width(100.0)
        .show(ui, |ui| {
            ui.strong("Root");
            ui.strong("Status");
            ui.strong("Started");
            ui.strong("Size");
            ui.strong("Files");
            ui.strong("Actions");
            ui.end_row();
            let history = analyzer.history.clone();
            for record in history {
                ui.label(&record.root_path);
                ui.label(&record.status);
                ui.label(&record.started_at);
                ui.label(format_bytes(record.total_size));
                ui.label(record.files_processed.to_string());
                ui.horizontal(|ui| {
                    if ui.button("Remove").clicked() {
                        match database.delete_scan(&record.id) {
                            Ok(()) => {
                                analyzer.error = None;
                                refresh_analyzer_history(analyzer, database);
                            }
                            Err(error) => {
                                analyzer.error =
                                    Some(format!("Could not remove scan history: {error}"));
                                tracing::error!(%error, scan_id = %record.id, "failed to remove scan");
                            }
                        }
                    }
                });
                ui.end_row();
            }
        });
}

fn format_duration(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    if seconds < 60 {
        format!("{}s", seconds)
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[allow(clippy::too_many_arguments)]
fn poll_health(
    receiver: &mut Option<mpsc::Receiver<Vec<DriveHealthReport>>>,
    reports: &mut Vec<DriveHealthReport>,
    database: &Database,
    warning_temperature: f32,
    critical_temperature: f32,
    retention_days: u32,
    alerts_enabled: bool,
    alerts: &mut AlertsUiState,
) {
    let Some(channel) = receiver.as_ref() else {
        return;
    };
    match channel.try_recv() {
        Ok(new_reports) => {
            for report in &new_reports {
                if let Err(error) = database.save_health_report(report) {
                    tracing::error!(drive = %report.drive_id, %error, "failed to persist health snapshot");
                }
                let findings = if alerts_enabled {
                    si_alerts::evaluate_drive_health(
                        report,
                        warning_temperature,
                        critical_temperature,
                    )
                } else {
                    Vec::new()
                };
                let active_conditions = findings
                    .iter()
                    .map(|finding| format!("{}:{}", report.drive_id, finding.condition))
                    .collect::<Vec<_>>();
                for finding in findings {
                    let condition_key = format!("{}:{}", report.drive_id, finding.condition);
                    let event = AlertEventInput {
                        condition_key: condition_key.clone(),
                        severity: finding.severity.to_owned(),
                        category: "Drive health".to_owned(),
                        device_id: Some(report.drive_id.clone()),
                        explanation: finding.explanation.clone(),
                        source: finding.source.clone(),
                        metric_value: health_alert_metric_value(report, &finding.condition),
                    };
                    match database.upsert_alert_event(&event) {
                        Ok(true) => tracing::warn!(
                            drive = %report.drive_id,
                            condition = %condition_key,
                            "new drive health alert"
                        ),
                        Ok(false) => {}
                        Err(error) => {
                            alerts.error = Some(format!("Could not persist health alert: {error}"));
                            tracing::error!(%error, "failed to persist health alert event");
                        }
                    }
                    let alert = si_storage::HealthAlertRecord {
                        condition_key,
                        drive_id: report.drive_id.clone(),
                        severity: finding.severity.to_owned(),
                        explanation: finding.explanation,
                        source: finding.source,
                    };
                    match database.upsert_health_alert(&alert) {
                        Ok(true) => tracing::warn!(
                            drive = %report.drive_id,
                            condition = %alert.condition_key,
                            explanation = %alert.explanation,
                            "new drive health alert"
                        ),
                        Ok(false) => {}
                        Err(error) => tracing::error!(%error, "failed to persist health alert"),
                    }
                }
                let mut resolvable = resolvable_health_conditions(report);
                if !alerts_enabled {
                    resolvable.extend([
                        "device-health-critical",
                        "device-health-warning",
                        "nvme-critical-warning",
                        "nvme-low-spare",
                        "temperature-critical",
                        "temperature-warning",
                        "nvme-endurance-used",
                        "nvme-media-errors",
                    ]);
                    if let Err(error) = database.resolve_health_alerts(&report.drive_id) {
                        tracing::error!(%error, "failed to resolve disabled health alerts");
                    }
                }
                for condition in &resolvable {
                    let key = format!("{}:{condition}", report.drive_id);
                    if !active_conditions.contains(&key) {
                        if let Err(error) = database.resolve_alert_event(&key) {
                            tracing::error!(%error, condition = %key, "failed to resolve health alert");
                        }
                    }
                }
                if !resolvable.is_empty() {
                    if let Err(error) =
                        database.reconcile_health_alerts(&report.drive_id, &active_conditions)
                    {
                        tracing::error!(%error, "failed to reconcile health alerts");
                    }
                }
                if let Err(error) = database.delete_old_health_snapshots(retention_days) {
                    tracing::error!(%error, "failed to enforce health history retention");
                }
                tracing::info!(
                    drive = %report.drive_id,
                    status = ?report.assessment.status,
                    providers = report.providers.len(),
                    "drive health collection completed"
                );
            }
            *reports = new_reports;
            *receiver = None;
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            tracing::error!("drive health collection worker disconnected");
            *receiver = None;
        }
        Err(mpsc::TryRecvError::Empty) => {}
    }
}

fn health_alert_metric_value(report: &DriveHealthReport, condition: &str) -> Option<String> {
    let nvme = report.nvme.as_ref()?;
    match condition {
        "nvme-critical-warning" => Some(format!("0x{:02X}", nvme.critical_warning)),
        "nvme-low-spare" => Some(format!(
            "{}% (threshold {}%)",
            nvme.available_spare_percent, nvme.available_spare_threshold_percent
        )),
        "temperature-critical" | "temperature-warning" => nvme
            .temperature_celsius
            .map(|value| format!("{value:.1} C")),
        "nvme-endurance-used" => Some(format!("{}%", nvme.percentage_used)),
        "nvme-media-errors" => Some(nvme.media_and_data_integrity_errors.to_string()),
        _ => None,
    }
}

fn resolvable_health_conditions(report: &DriveHealthReport) -> Vec<&'static str> {
    let mut conditions = Vec::new();
    if !matches!(
        report.assessment.status,
        HealthStatus::Unknown | HealthStatus::Unsupported
    ) {
        conditions.extend(["device-health-critical", "device-health-warning"]);
    }
    if report.nvme.is_some() {
        conditions.extend([
            "nvme-critical-warning",
            "nvme-low-spare",
            "temperature-critical",
            "temperature-warning",
            "nvme-endurance-used",
            "nvme-media-errors",
        ]);
    }
    conditions
}

fn start_health_collection(
    drives: &[PhysicalDrive],
    receiver: &mut Option<mpsc::Receiver<Vec<DriveHealthReport>>>,
    warning_temperature: u8,
    critical_temperature: u8,
) {
    let drives = drives.to_vec();
    let (sender, channel) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let reports = drives
            .iter()
            .map(|drive| {
                si_windows::collect_drive_health_with_thresholds(
                    drive,
                    f32::from(warning_temperature),
                    f32::from(critical_temperature),
                )
            })
            .collect::<Vec<_>>();
        let _ = sender.send(reports);
    });
    *receiver = Some(channel);
}

fn render_drive_health(ui: &mut Ui, drives: &[PhysicalDrive], state: DriveHealthUi<'_>) {
    let DriveHealthUi {
        reports,
        selected_drive,
        history,
        database,
        receiver,
        warning_temperature,
        critical_temperature,
    } = state;
    ui.heading("Drive Health");
    ui.label("Read-only hardware diagnostics. Unsupported or unavailable values remain unknown.");
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(receiver.is_none(), egui::Button::new("Refresh diagnostics"))
            .clicked()
        {
            start_health_collection(drives, receiver, warning_temperature, critical_temperature);
        }
        if receiver.is_some() {
            ui.spinner();
            ui.label("Collecting provider data...");
        }
    });
    if reports.is_empty() {
        ui.spinner();
        ui.label("Collecting drive health information...");
    }

    ui.horizontal_wrapped(|ui| {
        for drive in drives {
            let report = reports.iter().find(|report| report.drive_id == drive.id);
            let (status, temperature) = report
                .map(|report| {
                    (
                        health_status_label(report.assessment.status),
                        report
                            .nvme
                            .as_ref()
                            .and_then(|nvme| nvme.temperature_celsius)
                            .map(|value| format!("{value:.1} C"))
                            .unwrap_or_else(|| "Unavailable".to_owned()),
                    )
                })
                .unwrap_or_else(|| ("Collecting", "Unavailable".to_owned()));
            egui::Frame::group(ui.style())
                .fill(ui.visuals().faint_bg_color)
                .inner_margin(12.0)
                .rounding(8.0)
                .show(ui, |ui| {
                    ui.set_min_size(egui::vec2(220.0, 112.0));
                    ui.label(RichText::new(&drive.name).strong());
                    ui.label(&drive.interface);
                    ui.label(format!("Health: {status}"));
                    ui.label(format!("Temperature: {temperature}"));
                    ui.label(format!(
                        "Capacity: {}",
                        drive
                            .capacity_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "Unavailable".to_owned())
                    ));
                    ui.label(format!(
                        "Provider: {}",
                        report
                            .map(|report| {
                                if report.providers.iter().any(|provider| provider.supported) {
                                    "Available"
                                } else {
                                    "Unavailable"
                                }
                            })
                            .unwrap_or("Collecting")
                    ));
                    if ui.button("Details").clicked() {
                        *selected_drive = Some(drive.id.clone());
                        *history = database.health_history(&drive.id).unwrap_or_else(|error| {
                            tracing::error!(%error, "failed to load health history");
                            Vec::new()
                        });
                    }
                });
        }
    });

    let Some(selected) = selected_drive.as_deref() else {
        ui.add_space(12.0);
        ui.label("Select a detected drive to inspect its diagnostic report.");
        return;
    };
    let Some(drive) = drives.iter().find(|drive| drive.id == selected) else {
        ui.label("The selected drive is no longer present.");
        return;
    };
    ui.add_space(12.0);
    ui.separator();
    ui.heading(format!("{} - details", drive.name));
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "Model: {}",
            drive.model.as_deref().unwrap_or("Unavailable")
        ));
        ui.label(format!(
            "Serial: {}",
            drive.serial.as_deref().unwrap_or("Unavailable")
        ));
        ui.label(format!("Interface: {}", drive.interface));
        ui.label(format!(
            "Capacity: {}",
            drive
                .capacity_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "Unavailable".to_owned())
        ));
    });

    let Some(report) = reports.iter().find(|report| report.drive_id == selected) else {
        ui.label("No diagnostic report has been returned yet.");
        return;
    };
    ui.horizontal(|ui| {
        ui.strong(format!(
            "Assessment: {}",
            health_status_label(report.assessment.status)
        ));
        ui.label(&report.assessment.explanation);
    });
    if let Some(device_status) = &report.assessment.device_reported_status {
        ui.label(format!("Device-reported status: {device_status}"));
    }
    ui.label(format!(
        "Collected: {}",
        report.collected_at.format("%Y-%m-%d %H:%M:%S UTC")
    ));

    ui.add_space(8.0);
    ui.heading("Provider availability");
    for provider in &report.providers {
        ui.collapsing(
            format!(
                "{} - {}",
                provider.source,
                if provider.supported {
                    "available"
                } else {
                    "unavailable"
                }
            ),
            |ui| {
                if !provider.capabilities.is_empty() {
                    ui.label(format!(
                        "Capabilities: {}",
                        provider.capabilities.join(", ")
                    ));
                }
                if !provider.unsupported_metrics.is_empty() {
                    ui.label(format!(
                        "Unsupported metrics: {}",
                        provider.unsupported_metrics.join(", ")
                    ));
                }
                if let Some(error) = &provider.error {
                    ui.label(format!("Provider message: {error}"));
                }
            },
        );
    }

    if let Some(nvme) = &report.nvme {
        ui.add_space(8.0);
        ui.heading("NVMe SMART / Health Information");
        ui.label(format!("Critical Warning: 0x{:02X}", nvme.critical_warning));
        ui.label(format!(
            "Composite Temperature: {}",
            nvme.temperature_celsius
                .map(|temperature| format!("{temperature:.1} C"))
                .unwrap_or_else(|| "Unavailable".to_owned())
        ));
        ui.label(format!(
            "Available Spare: {}%",
            nvme.available_spare_percent
        ));
        ui.label(format!(
            "Available Spare Threshold: {}%",
            nvme.available_spare_threshold_percent
        ));
        ui.label(format!("Percentage Used: {}%", nvme.percentage_used));
        ui.label(format!(
            "Data Units Read: {} ({})",
            nvme.data_units_read,
            nvme.data_units_read_bytes
                .map(format_bytes_u128)
                .unwrap_or_else(|| "byte conversion overflow".to_owned())
        ));
        ui.label(format!(
            "Data Units Written: {} ({})",
            nvme.data_units_written,
            nvme.data_units_written_bytes
                .map(format_bytes_u128)
                .unwrap_or_else(|| "byte conversion overflow".to_owned())
        ));
        ui.label(format!("Host Read Commands: {}", nvme.host_read_commands));
        ui.label(format!("Host Write Commands: {}", nvme.host_write_commands));
        ui.label(format!(
            "Controller Busy Time: {} min",
            nvme.controller_busy_minutes
        ));
        ui.label(format!("Power Cycles: {}", nvme.power_cycles));
        ui.label(format!("Power On Hours: {}", nvme.power_on_hours));
        ui.label(format!("Unsafe Shutdowns: {}", nvme.unsafe_shutdowns));
        ui.label(format!(
            "Media / Data Integrity Errors: {}",
            nvme.media_and_data_integrity_errors
        ));
        ui.label(format!(
            "Error Information Log Entries: {}",
            nvme.error_information_log_entries
        ));
        ui.label(format!(
            "Temperature Sensors (K): {:?}",
            nvme.temperature_sensors_kelvin
        ));
        ui.label("Raw NVMe health log is preserved in history as JSON.");
    } else if !report.ata_attributes.is_empty() {
        ui.add_space(8.0);
        ui.heading("ATA SMART Attributes");
        ui.label(
            "Attribute names are conventional mappings; raw encodings remain vendor-specific.",
        );
        egui::ScrollArea::vertical()
            .max_height(280.0)
            .show(ui, |ui| {
                egui::Grid::new("ata-smart-attributes")
                    .striped(true)
                    .show(ui, |ui| {
                        for label in [
                            "ID",
                            "Attribute",
                            "Current",
                            "Worst",
                            "Threshold",
                            "Raw value",
                            "Status",
                        ] {
                            ui.strong(label);
                        }
                        ui.end_row();
                        for attribute in &report.ata_attributes {
                            ui.label(attribute.id.to_string());
                            ui.label(&attribute.name);
                            ui.label(attribute.current.to_string());
                            ui.label(attribute.worst.to_string());
                            ui.label(
                                attribute
                                    .threshold
                                    .map_or_else(|| "N/A".to_owned(), |value| value.to_string()),
                            );
                            ui.label(format!(
                                "{} (raw {:02X?})",
                                attribute.raw_value, attribute.raw_bytes
                            ));
                            ui.label(match attribute.threshold {
                                Some(threshold)
                                    if threshold > 0 && attribute.current <= threshold =>
                                {
                                    "Threshold exceeded"
                                }
                                Some(threshold) if threshold > 0 => "Within threshold",
                                _ => "Not assessed",
                            });
                            ui.end_row();
                        }
                    });
            });
    } else {
        ui.label("No SMART or NVMe health log is available for this device.");
    }

    ui.add_space(8.0);
    ui.heading("Health history");
    let temperature_points = history
        .iter()
        .enumerate()
        .filter_map(|(index, point)| point.temperature_celsius.map(|value| [index as f64, value]))
        .collect::<Vec<_>>();
    if temperature_points.is_empty() {
        ui.label(
            "No temperature history is available; unavailable values are not plotted as zero.",
        );
    } else {
        Plot::new("drive-health-temperature")
            .height(180.0)
            .show(ui, |plot_ui| {
                plot_ui.line(
                    Line::new(PlotPoints::from_iter(temperature_points)).name("Temperature C"),
                );
            });
    }
    let percentage_used_points = history
        .iter()
        .enumerate()
        .filter_map(|(index, point)| {
            point
                .percentage_used
                .map(|value| [index as f64, f64::from(value)])
        })
        .collect::<Vec<_>>();
    if percentage_used_points.is_empty() {
        ui.label("No SSD wear history is available for this drive.");
    } else {
        Plot::new("drive-health-wear")
            .height(160.0)
            .show(ui, |plot_ui| {
                plot_ui.line(
                    Line::new(PlotPoints::from_iter(percentage_used_points))
                        .name("NVMe endurance used (%)"),
                );
            });
    }
    let available_spare_points = history
        .iter()
        .enumerate()
        .filter_map(|(index, point)| {
            point
                .available_spare
                .map(|value| [index as f64, f64::from(value)])
        })
        .collect::<Vec<_>>();
    if available_spare_points.is_empty() {
        ui.label("No available-spare history is available for this drive.");
    } else {
        Plot::new("drive-health-spare")
            .height(160.0)
            .show(ui, |plot_ui| {
                plot_ui.line(
                    Line::new(PlotPoints::from_iter(available_spare_points))
                        .name("NVMe available spare (%)"),
                );
            });
    }
    if history.is_empty() {
        ui.label("No stored diagnostic history yet.");
    } else {
        ui.label(format!("{} diagnostic snapshots retained.", history.len()));
    }
}

fn health_status_label(status: HealthStatus) -> &'static str {
    match status {
        HealthStatus::Healthy => "Healthy (collected indicators)",
        HealthStatus::Warning => "Warning",
        HealthStatus::Critical => "Critical",
        HealthStatus::Unknown => "Unknown",
        HealthStatus::Unsupported => "Unsupported",
    }
}

fn format_bytes_u128(bytes: u128) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
