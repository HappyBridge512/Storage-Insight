//! Read-only filesystem scanner boundary.

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

pub struct ScanHandle;

pub fn validate_root(root: &Path) -> anyhow::Result<()> {
    if root.as_os_str().is_empty() {
        anyhow::bail!("scan root cannot be empty");
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_directory: bool,
    pub size_bytes: u64,
    pub modified_unix_seconds: Option<i64>,
    pub extension: Option<String>,
    pub hidden: bool,
    pub system: bool,
    pub reparse_point: bool,
    pub symlink: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderRecord {
    pub path: PathBuf,
    pub name: String,
    pub total_size: u64,
    pub file_count: u64,
    pub directory_count: u64,
    pub modified_unix_seconds: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanSummary {
    pub root: PathBuf,
    pub total_size: u64,
    pub file_count: u64,
    pub directory_count: u64,
    pub elapsed_ms: u64,
    pub error_count: u64,
    pub cancelled: bool,
    pub entries: Vec<ScanEntry>,
    pub folders: Vec<FolderRecord>,
}

#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub files_processed: u64,
    pub directories_processed: u64,
    pub errors: u64,
    pub current_path: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct WorkQueue {
    inner: Arc<Mutex<VecDeque<PathBuf>>>,
}

use std::collections::VecDeque;

impl WorkQueue {
    pub fn new(root: PathBuf) -> Self {
        let mut queue = VecDeque::new();
        queue.push_back(root);
        Self {
            inner: Arc::new(Mutex::new(queue)),
        }
    }

    fn pop(&self) -> Option<PathBuf> {
        self.inner.lock().ok()?.pop_front()
    }

    fn push(&self, path: PathBuf) {
        if let Ok(mut queue) = self.inner.lock() {
            queue.push_back(path);
        }
    }

    fn len(&self) -> usize {
        self.inner.lock().map(|queue| queue.len()).unwrap_or(0)
    }
}

struct InProcessGuard(Arc<AtomicU64>);

impl Drop for InProcessGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn scan_with_progress(
    root: impl AsRef<Path>,
    cancel: Arc<AtomicBool>,
    progress: mpsc::SyncSender<ScanProgress>,
) -> anyhow::Result<ScanSummary> {
    let root = root.as_ref().to_path_buf();
    validate_root(&root)?;
    let root_metadata = std::fs::symlink_metadata(&root).map_err(|error| {
        anyhow::anyhow!("scan root is unavailable {}: {}", root.display(), error)
    })?;
    if root_metadata.is_file() {
        anyhow::bail!("scan root must be a directory");
    }

    let start = Instant::now();
    let queue = WorkQueue::new(root.clone());
    let files = Arc::new(AtomicU64::new(0));
    let directories = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));
    let in_process = Arc::new(AtomicU64::new(0));
    let (entry_tx, entry_rx) = mpsc::sync_channel::<Vec<ScanEntry>>(8);
    let worker_count = 4usize;
    let mut workers = Vec::new();

    let progress_workers = progress.clone();
    let progress_tx = progress_workers.clone();

    for _ in 0..worker_count {
        let queue = WorkQueue {
            inner: queue.inner.clone(),
        };
        let cancel = cancel.clone();
        let files = files.clone();
        let directories = directories.clone();
        let errors = errors.clone();
        let in_process = in_process.clone();
        let entry_tx = entry_tx.clone();
        let progress_tx = progress_tx.clone();
        let started = start;

        workers.push(thread::spawn(move || loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Some(directory) = queue.pop() else {
                if queue.len() == 0 && in_process.load(Ordering::Relaxed) == 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            in_process.fetch_add(1, Ordering::Relaxed);
            let processing = InProcessGuard(Arc::clone(&in_process));
            process_directory(
                &directory,
                &queue,
                &cancel,
                &files,
                &directories,
                &errors,
                &entry_tx,
                &progress_tx,
                started,
            );
            drop(processing);
        }));
    }
    drop(entry_tx);

    let mut entries = Vec::new();
    let mut collected = 0usize;
    loop {
        match entry_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(mut batch) => {
                if !cancel.load(Ordering::Relaxed) {
                    collected += batch.len();
                    entries.append(&mut batch);
                }
                let _ = progress.try_send(ScanProgress {
                    files_processed: files.load(Ordering::Relaxed),
                    directories_processed: directories.load(Ordering::Relaxed),
                    errors: errors.load(Ordering::Relaxed),
                    current_path: format!("Collected {} entries", collected),
                    elapsed_ms: start.elapsed().as_millis().min(u64::MAX as u128) as u64,
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if workers.iter().all(|worker| worker.is_finished()) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let mut worker_panicked = false;
    for worker in workers {
        if worker.join().is_err() {
            worker_panicked = true;
        }
    }
    drop(progress_tx);
    if worker_panicked {
        anyhow::bail!("filesystem scan worker panicked");
    }

    entries.sort_by(|left, right| {
        scan_entry_parent(left)
            .cmp(scan_entry_parent(right))
            .then_with(|| left.path.cmp(&right.path))
    });
    let folders = aggregate_folders(&root, &mut entries);
    let file_count = files.load(Ordering::Relaxed);
    let directory_count = directories.load(Ordering::Relaxed);
    let total_size = entries
        .iter()
        .filter(|entry| !entry.is_directory)
        .map(|entry| entry.size_bytes)
        .fold(0u64, u64::saturating_add);

    Ok(ScanSummary {
        root,
        total_size,
        file_count,
        directory_count,
        elapsed_ms: start.elapsed().as_millis().min(u64::MAX as u128) as u64,
        error_count: errors.load(Ordering::Relaxed),
        cancelled: cancel.load(Ordering::Relaxed),
        entries,
        folders,
    })
}

#[allow(clippy::too_many_arguments)]
fn process_directory(
    directory: &Path,
    queue: &WorkQueue,
    cancel: &Arc<AtomicBool>,
    files: &Arc<AtomicU64>,
    directories: &Arc<AtomicU64>,
    errors: &Arc<AtomicU64>,
    entry_tx: &mpsc::SyncSender<Vec<ScanEntry>>,
    progress_tx: &mpsc::SyncSender<ScanProgress>,
    started: Instant,
) {
    directories.fetch_add(1, Ordering::Relaxed);
    let mut batch = Vec::new();
    let read_dir = match std::fs::read_dir(directory) {
        Ok(read_dir) => read_dir,
        Err(_) => {
            errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };

    for item in read_dir {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let item = match item {
            Ok(item) => item,
            Err(_) => {
                errors.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        let path = item.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                errors.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_owned();
        let is_directory = metadata.is_dir();
        let symlink = metadata.file_type().is_symlink();
        let reparse_point = is_reparse_point(&metadata);
        let hidden = is_hidden(&path);
        let system = is_system(&metadata);
        let size_bytes = if is_directory { 0 } else { metadata.len() };
        let extension = if is_directory {
            None
        } else {
            path.extension()
                .and_then(|value| value.to_str())
                .map(|value| value.to_ascii_lowercase())
        };
        let modified_unix_seconds = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map(|value| value.as_secs() as i64);

        batch.push(ScanEntry {
            path: path.clone(),
            name,
            is_directory,
            size_bytes,
            modified_unix_seconds,
            extension,
            hidden,
            system,
            reparse_point,
            symlink,
        });

        if is_directory {
            if !symlink && !reparse_point {
                queue.push(path);
            }
        } else {
            files.fetch_add(1, Ordering::Relaxed);
        }

        if batch.len() >= 256 {
            let _ = entry_tx.send(std::mem::take(&mut batch));
            let _ = progress_tx.try_send(ScanProgress {
                files_processed: files.load(Ordering::Relaxed),
                directories_processed: directories.load(Ordering::Relaxed),
                errors: errors.load(Ordering::Relaxed),
                current_path: directory.display().to_string(),
                elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            });
        }
    }
    if !batch.is_empty() {
        let _ = entry_tx.send(batch);
    }
}

fn scan_entry_parent(entry: &ScanEntry) -> &Path {
    entry.path.parent().unwrap_or_else(|| Path::new(""))
}

fn aggregate_folders(root: &Path, entries: &mut [ScanEntry]) -> Vec<FolderRecord> {
    let mut folder_sizes: BTreeMap<PathBuf, (u64, u64, u64, Option<i64>)> = BTreeMap::new();
    let mut entry_children: HashMap<PathBuf, u64> = HashMap::new();
    let mut directory_count: HashMap<PathBuf, u64> = HashMap::new();

    for entry in entries.iter() {
        if entry.is_directory {
            let parent = entry.path.parent().unwrap_or(root).to_path_buf();
            let count = directory_count.entry(parent).or_insert(0);
            *count = count.saturating_add(1);
            continue;
        }
        let mut parent = entry.path.parent();
        while let Some(folder) = parent {
            let record = folder_sizes
                .entry(folder.to_path_buf())
                .or_insert((0, 0, 0, None));
            record.0 = record.0.saturating_add(entry.size_bytes);
            record.1 = record.1.saturating_add(1);
            if let Some(modified) = entry.modified_unix_seconds {
                record.3 = Some(record.3.map_or(modified, |value| value.max(modified)));
            }
            if folder == root {
                break;
            }
            parent = folder.parent();
        }
        if let Some(folder) = entry.path.parent() {
            let count = entry_children.entry(folder.to_path_buf()).or_insert(0);
            *count = count.saturating_add(1);
        }
    }

    for entry in entries.iter_mut().filter(|entry| entry.is_directory) {
        entry.size_bytes = folder_sizes
            .get(&entry.path)
            .map(|record| record.0)
            .unwrap_or(0);
    }

    let mut folders = Vec::new();
    folders.push(FolderRecord {
        path: root.to_path_buf(),
        name: root
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("Root")
            .to_owned(),
        total_size: folder_sizes.get(root).map(|value| value.0).unwrap_or(0),
        file_count: folder_sizes
            .get(root)
            .map(|value| value.1)
            .unwrap_or(entry_children.get(root).copied().unwrap_or(0)),
        directory_count: directory_count.get(root).copied().unwrap_or(0),
        modified_unix_seconds: folder_sizes.get(root).and_then(|value| value.3),
    });

    for entry in entries.iter().filter(|entry| entry.is_directory) {
        let record = folder_sizes.get(&entry.path);
        folders.push(FolderRecord {
            path: entry.path.clone(),
            name: entry.name.clone(),
            total_size: record.map(|value| value.0).unwrap_or(0),
            file_count: record.map(|value| value.1).unwrap_or(0),
            directory_count: directory_count.get(&entry.path).copied().unwrap_or(0),
            modified_unix_seconds: entry.modified_unix_seconds,
        });
    }
    folders.sort_by_key(|folder| std::cmp::Reverse(folder.total_size));
    folders
}

#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn is_hidden(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            return metadata.file_attributes() & 0x2 != 0;
        }
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

fn is_system(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x4 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

pub fn classify_extension(extension: Option<&str>) -> &'static str {
    match extension.map(|value| value.to_ascii_lowercase()).as_deref() {
        Some("jpg" | "jpeg" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "svg") => {
            "Images"
        }
        Some("mp4" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "flv" | "m4v") => "Videos",
        Some("mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma") => "Audio",
        Some(
            "doc" | "docx" | "pdf" | "txt" | "rtf" | "xls" | "xlsx" | "ppt" | "pptx" | "odt"
            | "csv",
        ) => "Documents",
        Some("zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso") => "Archives",
        Some("exe" | "msi" | "dll" | "sys" | "com") => "Applications",
        Some(
            "rs" | "c" | "cpp" | "h" | "hpp" | "py" | "js" | "ts" | "tsx" | "jsx" | "html" | "css"
            | "json" | "toml" | "yaml" | "yml" | "xml" | "cs" | "java" | "go",
        ) => "Development",
        Some(_) => "Other",
        None => "No extension",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateFile {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_unix_seconds: Option<i64>,
    pub sha256: String,
    pub file_identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub sha256: String,
    pub size_bytes: u64,
    pub files: Vec<DuplicateFile>,
    pub total_listed_bytes: u64,
    pub potential_savings_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateScanIssue {
    pub path: PathBuf,
    pub explanation: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DuplicateScanProgress {
    pub files_examined: u64,
    pub files_checked: u64,
    pub groups_found: u64,
    pub errors: u64,
    pub skipped_system_files: u64,
    pub skipped_changed_files: u64,
    pub current_path: String,
    pub complete: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DuplicateScanResult {
    pub groups: Vec<DuplicateGroup>,
    pub files_examined: u64,
    pub files_checked: u64,
    pub error_count: u64,
    pub skipped_system_files: u64,
    pub skipped_changed_files: u64,
    pub cancelled: bool,
    pub issues: Vec<DuplicateScanIssue>,
}

#[derive(Clone)]
struct DuplicateCandidate {
    path: PathBuf,
    size_bytes: u64,
    modified: Option<std::time::SystemTime>,
}

const MAX_DUPLICATE_ISSUES: usize = 1_000;

pub fn find_duplicates(
    roots: &[PathBuf],
    cancel: Arc<AtomicBool>,
    progress: mpsc::SyncSender<DuplicateScanProgress>,
) -> anyhow::Result<DuplicateScanResult> {
    find_duplicates_with_io(
        roots,
        cancel,
        progress,
        |path| std::fs::File::open(path),
        default_file_identity,
    )
}

pub fn find_duplicates_with_io<OpenFile, FileIdentity>(
    roots: &[PathBuf],
    cancel: Arc<AtomicBool>,
    progress: mpsc::SyncSender<DuplicateScanProgress>,
    open_file: OpenFile,
    file_identity: FileIdentity,
) -> anyhow::Result<DuplicateScanResult>
where
    OpenFile: Fn(&Path) -> std::io::Result<std::fs::File> + Sync + Send,
    FileIdentity: Fn(&std::fs::File) -> std::io::Result<Option<String>> + Sync + Send,
{
    find_duplicates_with_io_threads(roots, cancel, progress, open_file, file_identity, 4)
}

pub fn find_duplicates_with_io_threads<OpenFile, FileIdentity>(
    roots: &[PathBuf],
    cancel: Arc<AtomicBool>,
    progress: mpsc::SyncSender<DuplicateScanProgress>,
    open_file: OpenFile,
    file_identity: FileIdentity,
    hash_threads: usize,
) -> anyhow::Result<DuplicateScanResult>
where
    OpenFile: Fn(&Path) -> std::io::Result<std::fs::File> + Sync + Send,
    FileIdentity: Fn(&std::fs::File) -> std::io::Result<Option<String>> + Sync + Send,
{
    use std::collections::HashSet;

    if roots.is_empty() {
        anyhow::bail!("select at least one directory or volume");
    }

    let mut candidates_by_size: HashMap<u64, Vec<DuplicateCandidate>> = HashMap::new();
    let mut result = DuplicateScanResult::default();
    let mut pending = roots.to_vec();
    let mut progress_state = DuplicateScanProgress::default();

    while let Some(directory) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        progress_state.current_path = directory.display().to_string();
        let directory_metadata = match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !is_reparse_point(&metadata) => metadata,
            Ok(_) => {
                record_duplicate_issue(
                    &mut result,
                    &mut progress_state,
                    directory,
                    "Root is not an accessible, non-reparse directory.",
                );
                continue;
            }
            Err(error) => {
                record_duplicate_issue(
                    &mut result,
                    &mut progress_state,
                    directory,
                    &format!("Cannot inspect scan root: {error}"),
                );
                continue;
            }
        };
        let _ = directory_metadata;
        let read_dir = match std::fs::read_dir(&directory) {
            Ok(read_dir) => read_dir,
            Err(error) => {
                record_duplicate_issue(
                    &mut result,
                    &mut progress_state,
                    directory,
                    &format!("Cannot read directory: {error}"),
                );
                continue;
            }
        };

        for item in read_dir {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            let item = match item {
                Ok(item) => item,
                Err(error) => {
                    record_duplicate_issue(
                        &mut result,
                        &mut progress_state,
                        directory.clone(),
                        &format!("Cannot enumerate directory entry: {error}"),
                    );
                    continue;
                }
            };
            let path = item.path();
            progress_state.current_path = path.display().to_string();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    record_duplicate_issue(
                        &mut result,
                        &mut progress_state,
                        path,
                        &format!("Cannot inspect file: {error}"),
                    );
                    continue;
                }
            };
            if metadata.is_dir() {
                if !metadata.file_type().is_symlink() && !is_reparse_point(&metadata) {
                    pending.push(path);
                }
                continue;
            }
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || is_reparse_point(&metadata)
            {
                continue;
            }
            result.files_examined = result.files_examined.saturating_add(1);
            progress_state.files_examined = result.files_examined;
            if is_system(&metadata) {
                result.skipped_system_files = result.skipped_system_files.saturating_add(1);
                progress_state.skipped_system_files = result.skipped_system_files;
                continue;
            }
            candidates_by_size
                .entry(metadata.len())
                .or_default()
                .push(DuplicateCandidate {
                    path,
                    size_bytes: metadata.len(),
                    modified: metadata.modified().ok(),
                });
            let _ = progress.try_send(progress_state.clone());
        }
    }

    if result.cancelled {
        progress_state.complete = true;
        let _ = progress.try_send(progress_state);
        return Ok(result);
    }

    let candidates = candidates_by_size
        .into_values()
        .filter(|files| files.len() > 1)
        .flatten()
        .collect::<Vec<_>>();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(hash_threads.clamp(1, 8))
        .build()
        .map_err(|error| anyhow::anyhow!("could not create bounded hash workers: {error}"))?;
    let checked = std::sync::atomic::AtomicU64::new(0);
    let changed_count = std::sync::atomic::AtomicU64::new(0);
    let hashed = pool.install(|| {
        use rayon::prelude::*;
        candidates
            .par_iter()
            .filter_map(|candidate| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let hashed =
                    hash_duplicate_candidate(candidate, &cancel, &open_file, &file_identity);
                checked.fetch_add(1, Ordering::Relaxed);
                match hashed {
                    Ok(file) => Some(Ok(file)),
                    Err(DuplicateHashError::Changed(explanation)) => {
                        let skipped_changed_files =
                            changed_count.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = progress.try_send(DuplicateScanProgress {
                            files_examined: result.files_examined,
                            files_checked: checked.load(Ordering::Relaxed),
                            groups_found: 0,
                            errors: result.error_count,
                            skipped_system_files: result.skipped_system_files,
                            skipped_changed_files,
                            current_path: candidate.path.display().to_string(),
                            complete: false,
                        });
                        Some(Err((candidate.path.clone(), explanation, true)))
                    }
                    Err(DuplicateHashError::Cancelled) => None,
                    Err(DuplicateHashError::Failed(explanation)) => {
                        Some(Err((candidate.path.clone(), explanation, false)))
                    }
                }
            })
            .collect::<Vec<_>>()
    });

    let mut files_by_hash: HashMap<String, Vec<DuplicateFile>> = HashMap::new();
    for item in hashed {
        match item {
            Ok(file) => files_by_hash
                .entry(file.sha256.clone())
                .or_default()
                .push(file),
            Err((path, explanation, changed)) => {
                if changed {
                    result.skipped_changed_files = result.skipped_changed_files.saturating_add(1);
                }
                record_duplicate_issue(&mut result, &mut progress_state, path, &explanation);
            }
        }
    }

    result.files_checked = checked.load(Ordering::Relaxed);
    result.skipped_changed_files = changed_count.load(Ordering::Relaxed);
    result.cancelled = cancel.load(Ordering::Relaxed);
    if !result.cancelled {
        for (sha256, files) in files_by_hash {
            let mut distinct_files = Vec::new();
            let mut seen_identities = HashSet::new();
            for file in files {
                if file
                    .file_identity
                    .as_ref()
                    .is_some_and(|identity| !seen_identities.insert(identity.clone()))
                {
                    continue;
                }
                distinct_files.push(file);
            }
            if distinct_files.len() < 2 {
                continue;
            }
            distinct_files.sort_by(|left, right| left.path.cmp(&right.path));
            let size_bytes = distinct_files[0].size_bytes;
            let total_listed_bytes = size_bytes.saturating_mul(distinct_files.len() as u64);
            let potential_savings_bytes = distinct_files
                .iter()
                .all(|file| file.file_identity.is_some())
                .then(|| size_bytes.saturating_mul((distinct_files.len() - 1) as u64));
            result.groups.push(DuplicateGroup {
                sha256,
                size_bytes,
                files: distinct_files,
                total_listed_bytes,
                potential_savings_bytes,
            });
        }
    }
    result
        .groups
        .sort_by_key(|group| std::cmp::Reverse(group.size_bytes));
    progress_state.files_examined = result.files_examined;
    progress_state.files_checked = result.files_checked;
    progress_state.groups_found = result.groups.len() as u64;
    progress_state.errors = result.error_count;
    progress_state.skipped_system_files = result.skipped_system_files;
    progress_state.skipped_changed_files = result.skipped_changed_files;
    progress_state.complete = true;
    let _ = progress.try_send(progress_state);
    Ok(result)
}

enum DuplicateHashError {
    Changed(String),
    Cancelled,
    Failed(String),
}

fn hash_duplicate_candidate<OpenFile, FileIdentity>(
    candidate: &DuplicateCandidate,
    cancel: &AtomicBool,
    open_file: &OpenFile,
    file_identity: &FileIdentity,
) -> Result<DuplicateFile, DuplicateHashError>
where
    OpenFile: Fn(&Path) -> std::io::Result<std::fs::File>,
    FileIdentity: Fn(&std::fs::File) -> std::io::Result<Option<String>>,
{
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let path_metadata = std::fs::symlink_metadata(&candidate.path).map_err(|error| {
        DuplicateHashError::Failed(format!("Cannot recheck file before hashing: {error}"))
    })?;
    if !same_candidate_metadata(candidate, &path_metadata)
        || path_metadata.file_type().is_symlink()
        || is_reparse_point(&path_metadata)
        || is_system(&path_metadata)
    {
        return Err(DuplicateHashError::Changed(
            "File metadata or type changed before hashing; skipped.".to_owned(),
        ));
    }

    let mut file = open_file(&candidate.path)
        .map_err(|error| DuplicateHashError::Failed(format!("Cannot open file: {error}")))?;
    let opened_metadata = file.metadata().map_err(|error| {
        DuplicateHashError::Failed(format!("Cannot inspect opened file: {error}"))
    })?;
    if !same_candidate_metadata(candidate, &opened_metadata)
        || is_reparse_point(&opened_metadata)
        || !opened_metadata.is_file()
    {
        return Err(DuplicateHashError::Changed(
            "Opened file no longer matches the scanned file; skipped.".to_owned(),
        ));
    }
    let identity_before = file_identity(&file)
        .map_err(|error| DuplicateHashError::Failed(format!("Cannot identify file: {error}")))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(DuplicateHashError::Cancelled);
        }
        let bytes_read = file
            .read(&mut buffer)
            .map_err(|error| DuplicateHashError::Failed(format!("Cannot read file: {error}")))?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    let final_handle_metadata = file.metadata().map_err(|error| {
        DuplicateHashError::Failed(format!("Cannot recheck opened file: {error}"))
    })?;
    let final_path_metadata = std::fs::symlink_metadata(&candidate.path).map_err(|error| {
        DuplicateHashError::Changed(format!("File disappeared while hashing: {error}"))
    })?;
    let identity_after = file_identity(&file).map_err(|error| {
        DuplicateHashError::Failed(format!("Cannot recheck file identity: {error}"))
    })?;
    if !same_candidate_metadata(candidate, &final_handle_metadata)
        || !same_candidate_metadata(candidate, &final_path_metadata)
        || final_path_metadata.file_type().is_symlink()
        || is_reparse_point(&final_path_metadata)
        || identity_before != identity_after
    {
        return Err(DuplicateHashError::Changed(
            "File changed or was replaced while hashing; skipped.".to_owned(),
        ));
    }
    let modified_unix_seconds = candidate
        .modified
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|modified| modified.as_secs().min(i64::MAX as u64) as i64);
    Ok(DuplicateFile {
        path: candidate.path.clone(),
        size_bytes: candidate.size_bytes,
        modified_unix_seconds,
        sha256: format!("{:x}", hasher.finalize()),
        file_identity: identity_before,
    })
}

fn same_candidate_metadata(candidate: &DuplicateCandidate, metadata: &std::fs::Metadata) -> bool {
    metadata.is_file()
        && metadata.len() == candidate.size_bytes
        && metadata.modified().ok() == candidate.modified
}

fn record_duplicate_issue(
    result: &mut DuplicateScanResult,
    progress: &mut DuplicateScanProgress,
    path: PathBuf,
    explanation: &str,
) {
    result.error_count = result.error_count.saturating_add(1);
    progress.errors = result.error_count;
    if result.issues.len() < MAX_DUPLICATE_ISSUES {
        result.issues.push(DuplicateScanIssue {
            path,
            explanation: explanation.to_owned(),
        });
    }
}

fn default_file_identity(file: &std::fs::File) -> std::io::Result<Option<String>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        return Ok(Some(format!("{}:{}", metadata.dev(), metadata.ino())));
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_nested_files_and_empty_directory() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(directory.path().join("one.txt"), b"1234").unwrap();
        std::fs::write(nested.join("two.bin"), b"123456").unwrap();
        std::fs::create_dir(nested.join("empty")).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = mpsc::sync_channel(1);
        let summary = scan_with_progress(directory.path(), cancel, tx).unwrap();
        assert_eq!(summary.file_count, 2);
        assert!(summary.directory_count >= 3);
        assert_eq!(summary.total_size, 10);
        assert_eq!(
            summary
                .entries
                .iter()
                .find(|entry| entry.path == nested)
                .unwrap()
                .size_bytes,
            6
        );
        assert!(summary
            .entries
            .windows(2)
            .all(|entries| scan_entry_parent(&entries[0]) <= scan_entry_parent(&entries[1])));
    }

    #[test]
    fn bounded_batch_channel_completes_large_flat_scan() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..2048 {
            std::fs::write(directory.path().join(format!("{index}.dat")), b"x").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = mpsc::sync_channel(1);

        let summary = scan_with_progress(directory.path(), cancel, tx).unwrap();

        assert_eq!(summary.file_count, 2048);
        assert_eq!(summary.entries.len(), 2048);
    }

    #[test]
    fn missing_directory_returns_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = mpsc::sync_channel(1);
        let result = scan_with_progress(&missing, cancel, tx);
        assert!(result.is_err());
    }

    #[test]
    fn cancellation_returns_cancelled_summary() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..100 {
            std::fs::write(directory.path().join(format!("{index}.txt")), b"x").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(true));
        let (tx, _rx) = mpsc::sync_channel(1);
        let summary = scan_with_progress(directory.path(), cancel, tx).unwrap();
        assert!(summary.cancelled);
    }

    #[test]
    fn classifies_extensions() {
        assert_eq!(classify_extension(Some("PNG")), "Images");
        assert_eq!(classify_extension(Some("zip")), "Archives");
        assert_eq!(classify_extension(Some("rs")), "Development");
        assert_eq!(classify_extension(None), "No extension");
    }

    #[test]
    fn rejects_empty_scan_root() {
        assert!(validate_root(Path::new("")).is_err());
    }

    #[test]
    fn groups_only_files_with_matching_sha256_contents() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("first.bin"), b"same").unwrap();
        std::fs::write(directory.path().join("copy.bin"), b"same").unwrap();
        std::fs::write(directory.path().join("same-size.bin"), b"else").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (progress_tx, _progress_rx) = mpsc::sync_channel(1);
        let result = find_duplicates_with_io(
            &[directory.path().to_path_buf()],
            cancel,
            progress_tx,
            |path| std::fs::File::open(path),
            |_| Ok(None),
        )
        .unwrap();

        assert_eq!(result.files_examined, 3);
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].files.len(), 2);
        assert_eq!(result.groups[0].size_bytes, 4);
        assert_eq!(result.groups[0].potential_savings_bytes, None);
    }

    #[test]
    fn skips_file_changed_between_enumeration_and_hashing() {
        use std::sync::atomic::AtomicBool;

        let directory = tempfile::tempdir().unwrap();
        let changed = directory.path().join("changed.bin");
        std::fs::write(&changed, b"same").unwrap();
        std::fs::write(directory.path().join("candidate.bin"), b"same").unwrap();
        let changed_once = Arc::new(AtomicBool::new(false));
        let changed_for_open = changed.clone();
        let changed_once_for_open = Arc::clone(&changed_once);
        let (progress_tx, _progress_rx) = mpsc::sync_channel(1);
        let result = find_duplicates_with_io(
            &[directory.path().to_path_buf()],
            Arc::new(AtomicBool::new(false)),
            progress_tx,
            move |path| {
                if path == changed_for_open && !changed_once_for_open.swap(true, Ordering::Relaxed)
                {
                    std::fs::write(path, b"changed-size").unwrap();
                }
                std::fs::File::open(path)
            },
            |_| Ok(None),
        )
        .unwrap();

        assert_eq!(result.skipped_changed_files, 1);
        assert_eq!(result.error_count, 1);
        assert!(result.groups.is_empty());
        assert!(result
            .issues
            .iter()
            .any(|issue| issue.explanation.contains("matches the scanned file")));
    }

    #[test]
    fn cancellation_stops_duplicate_enumeration() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("sample.bin"), b"data").unwrap();
        let (progress_tx, _progress_rx) = mpsc::sync_channel(1);
        let result = find_duplicates(
            &[directory.path().to_path_buf()],
            Arc::new(AtomicBool::new(true)),
            progress_tx,
        )
        .unwrap();
        assert!(result.cancelled);
        assert!(result.groups.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn hard_links_are_not_counted_as_reclaimable_duplicate_copies() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.bin");
        std::fs::write(&original, b"same").unwrap();
        std::fs::hard_link(&original, directory.path().join("hard-link.bin")).unwrap();
        std::fs::write(directory.path().join("independent.bin"), b"same").unwrap();
        let (progress_tx, _progress_rx) = mpsc::sync_channel(1);
        let result = find_duplicates(
            &[directory.path().to_path_buf()],
            Arc::new(AtomicBool::new(false)),
            progress_tx,
        )
        .unwrap();
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].files.len(), 2);
        assert_eq!(result.groups[0].potential_savings_bytes, Some(4));
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_directory_symlinks_during_duplicate_scan() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let linked = directory.path().join("linked");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("one.bin"), b"same").unwrap();
        std::fs::write(directory.path().join("copy.bin"), b"same").unwrap();
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        let (progress_tx, _progress_rx) = mpsc::sync_channel(1);
        let result = find_duplicates(
            &[directory.path().to_path_buf()],
            Arc::new(AtomicBool::new(false)),
            progress_tx,
        )
        .unwrap();
        assert_eq!(result.files_examined, 2);
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].files.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("inside.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&target, directory.path().join("link")).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = mpsc::sync_channel(1);
        let summary = scan_with_progress(directory.path(), cancel, tx).unwrap();
        assert_eq!(summary.file_count, 1);
    }
}
