use clap::Parser;
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, OsString};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_EXTERNAL_BACKING;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
};

const SERVICE_NAME: &str = "AutoCompactService";
const SERVICE_DISPLAY_NAME: &str = "Auto Compact (WOF)";

// Windows file attributes to skip
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400; // Includes symlinks, OneDrive placeholders, and already WOF-compressed files
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

// Win32 error codes
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_COMPRESSION_NOT_BENEFICIAL: i32 = 344;

// WOF constants
const WOF_CURRENT_VERSION: u32 = 1;
const WOF_PROVIDER_FILE: u32 = 2;

#[repr(C)]
struct WofFileCompressionRequest {
    version: u32,
    provider: u32,
    algorithm: u32,
    flags: u32,
}

#[derive(Clone, Copy, Debug)]
enum CompressionAlgorithm {
    Xpress4k = 0,
    Lzx = 1,
    Xpress8k = 2,
    Xpress16k = 3,
}

impl CompressionAlgorithm {
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "xpress4k" => Ok(Self::Xpress4k),
            "xpress8k" => Ok(Self::Xpress8k),
            "xpress16k" => Ok(Self::Xpress16k),
            "lzx" => Ok(Self::Lzx),
            other => Err(format!(
                "Unsupported algorithm '{other}'. Expected: xpress4k, xpress8k, xpress16k, lzx"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Xpress4k => "XPRESS4K",
            Self::Xpress8k => "XPRESS8K",
            Self::Xpress16k => "XPRESS16K",
            Self::Lzx => "LZX",
        }
    }
}

#[derive(Parser)]
#[command(author, version, about = "Windows 11 background WOF file compression service")]
struct Cli {
    /// Install the Windows service
    #[arg(long)]
    install: bool,

    /// Uninstall the Windows service
    #[arg(long)]
    uninstall: bool,

    /// Run in foreground console mode for debugging
    #[arg(long)]
    console: bool,
}

#[derive(Clone, Debug)]
struct AppConfig {
    algorithm: CompressionAlgorithm,
    debounce: Duration,
    min_size_bytes: u64,
    workers: usize,
    exclude_ext: HashSet<String>,
    paths: Vec<PathBuf>,
}

impl AppConfig {
    fn load(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;

        let mut algorithm = CompressionAlgorithm::Xpress16k;
        let mut debounce_secs = 15u64;
        let mut min_size_kb = 64u64;
        let mut workers = 2usize;
        let mut exclude_ext = HashSet::new();
        let mut paths = Vec::new();
        let mut section = String::new();

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                continue;
            }

            match section.as_str() {
                "settings" => {
                    if let Some((k, v)) = line.split_once('=') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim();
                        match key.as_str() {
                            "algorithm" => algorithm = CompressionAlgorithm::from_str(val)?,
                            "debounce_secs" => debounce_secs = val.parse().unwrap_or(15),
                            "min_size_kb" => min_size_kb = val.parse().unwrap_or(64),
                            "workers" => workers = val.parse().unwrap_or(2).max(1),
                            _ => warn!("Unknown setting in config.ini: {key}"),
                        }
                    }
                }
                "exclude_ext" => {
                    for ext in line.split(',') {
                        let clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
                        if !clean.is_empty() {
                            exclude_ext.insert(clean);
                        }
                    }
                }
                "paths" | "" => {
                    let expanded = expand_config_path(line);
                    if expanded.is_empty() {
                        warn!("No existing directories matched config entry: {line}");
                    } else {
                        paths.extend(expanded);
                    }
                }
                _ => {}
            }
        }

        if paths.is_empty() {
            return Err("No valid directories configured under [paths] in config.ini".into());
        }

        Ok(Self {
            algorithm,
            debounce: Duration::from_secs(debounce_secs),
            min_size_bytes: min_size_kb * 1024,
            workers,
            exclude_ext,
            paths,
        })
    }
}

fn expand_config_path(raw: &str) -> Vec<PathBuf> {
    let lower = raw.to_ascii_lowercase();
    let uses_user_var = lower.contains("%userprofile%")
        || lower.contains("%localappdata%")
        || lower.contains("%appdata%");

    let is_system_profile = std::env::var("USERPROFILE")
        .map(|p| p.to_ascii_lowercase().ends_with("systemprofile"))
        .unwrap_or(false);

    let mut results = Vec::new();

    if uses_user_var && is_system_profile {
        if let Some(users_root) = std::env::var_os("PUBLIC")
            .as_deref()
            .and_then(|p| Path::new(p).parent().map(|d| d.to_path_buf()))
        {
            if let Ok(entries) = fs::read_dir(users_root) {
                for entry in entries.flatten() {
                    let profile_dir = entry.path();
                    if !profile_dir.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if matches!(
                        name.as_str(),
                        "public" | "default" | "default user" | "all users"
                    ) {
                        continue;
                    }

                    let mut candidate = replace_ci(raw, "%USERPROFILE%", &profile_dir.to_string_lossy());
                    candidate = replace_ci(
                        &candidate,
                        "%LOCALAPPDATA%",
                        &profile_dir.join("AppData\\Local").to_string_lossy(),
                    );
                    candidate = replace_ci(
                        &candidate,
                        "%APPDATA%",
                        &profile_dir.join("AppData\\Roaming").to_string_lossy(),
                    );

                    let path = PathBuf::from(expand_env_vars(&candidate));
                    if path.exists() {
                        results.push(path);
                    }
                }
            }
        }
        return results;
    }

    let path = PathBuf::from(expand_env_vars(raw));
    if path.exists() {
        results.push(path);
    }
    results
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        if let Some(end) = after_start.find('%') {
            let var_name = &after_start[..end];
            if !var_name.is_empty() {
                if let Ok(val) = std::env::var(var_name) {
                    out.push_str(&val);
                    rest = &after_start[end + 1..];
                    continue;
                }
            }
            out.push('%');
            out.push_str(var_name);
            out.push('%');
            rest = &after_start[end + 1..];
        } else {
            out.push('%');
            out.push_str(after_start);
            return out;
        }
    }

    out.push_str(rest);
    out
}

fn replace_ci(haystack: &str, needle: &str, replacement: &str) -> String {
    let lower_haystack = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;

    for (idx, _) in lower_haystack.match_indices(&lower_needle) {
        out.push_str(&haystack[last..idx]);
        out.push_str(replacement);
        last = idx + needle.len();
    }
    out.push_str(&haystack[last..]);
    out
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn init_logging() -> tracing_appender::non_blocking::WorkerGuard {
    let log_dir = exe_dir().join("logs");
    let _ = fs::create_dir_all(&log_dir);
    let file_appender = tracing_appender::rolling::daily(log_dir, "auto-compact.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .init();

    guard
}

fn main() {
    let cli = Cli::parse();

    if cli.install {
        if let Err(e) = install_service() {
            eprintln!("Failed to install service: {e}");
            std::process::exit(1);
        }
        println!("Service '{SERVICE_NAME}' installed successfully (AutoStart).");
        return;
    }

    if cli.uninstall {
        if let Err(e) = uninstall_service() {
            eprintln!("Failed to uninstall service: {e}");
            std::process::exit(1);
        }
        println!("Service '{SERVICE_NAME}' uninstalled.");
        return;
    }

    if cli.console {
        tracing_subscriber::fmt::init();
        let stop = Arc::new(AtomicBool::new(false));
        run_worker_loop(stop);
        return;
    }

    if let Err(e) = service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
        eprintln!("Failed to start service dispatcher (use --console for foreground mode): {e}");
        std::process::exit(1);
    }
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_arguments: Vec<OsString>) {
    let _guard = init_logging();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_handler = Arc::clone(&stop_flag);

    let status_handle = match service_control_handler::register(SERVICE_NAME, move |control| {
        match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                stop_handler.store(true, Ordering::SeqCst);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    }) {
        Ok(h) => h,
        Err(e) => {
            error!("Failed to register service control handler: {e}");
            return;
        }
    };

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });

    info!("Service started");
    run_worker_loop(stop_flag);
    info!("Service stopped");

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });
}

fn run_worker_loop(stop_flag: Arc<AtomicBool>) {
    unsafe {
        if SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) == 0 {
            warn!(
                "Failed to lower process priority: {}",
                io::Error::last_os_error()
            );
        }
    }

    let config_path = exe_dir().join("config.ini");
    let config = match AppConfig::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            error!("{e}");
            return;
        }
    };

    info!(
        "Loaded config: algorithm={}, paths={}, workers={}, debounce={}s, min_size={}KB",
        config.algorithm.as_str(),
        config.paths.len(),
        config.workers,
        config.debounce.as_secs(),
        config.min_size_bytes / 1024
    );

    let pending: Arc<Mutex<HashMap<PathBuf, (Instant, u32)>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let recently_compressed: Arc<Mutex<HashMap<PathBuf, Instant>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let (fs_tx, fs_rx) = mpsc::channel();
    let mut watcher = match RecommendedWatcher::new(fs_tx, Config::default()) {
        Ok(w) => w,
        Err(e) => {
            error!("Failed to initialize filesystem watcher: {e}");
            return;
        }
    };

    for dir in &config.paths {
        if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
            error!("Failed to watch directory {}: {e}", dir.display());
        } else {
            info!("Watching directory: {}", dir.display());
        }
    }

    let (job_tx, job_rx) = mpsc::channel::<(PathBuf, u32)>();
    let job_rx = Arc::new(Mutex::new(job_rx));

    for _ in 0..config.workers {
        let rx = Arc::clone(&job_rx);
        let cfg = config.clone();
        let pending_ref = Arc::clone(&pending);
        let recent_ref = Arc::clone(&recently_compressed);

        thread::spawn(move || loop {
            let item = {
                let lock = rx.lock().unwrap();
                lock.recv()
            };
            let Ok((path, attempt)) = item else { break };

            match try_compress(&path, &cfg) {
                CompressOutcome::Compressed => {
                    recent_ref.lock().unwrap().insert(path, Instant::now());
                }
                CompressOutcome::Skipped => {}
                CompressOutcome::Locked => {
                    if attempt < 10 {
                        let backoff = Duration::from_secs(15 * (attempt as u64 + 1).min(4));
                        pending_ref
                            .lock()
                            .unwrap()
                            .insert(path, (Instant::now() + backoff, attempt + 1));
                    } else {
                        warn!(
                            "File remained locked after max retries, skipping: {}",
                            path.display()
                        );
                    }
                }
            }
        });
    }

    while !stop_flag.load(Ordering::Relaxed) {
        while let Ok(res) = fs_rx.try_recv() {
            if let Ok(event) = res {
                if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                    for path in event.paths {
                        if should_consider(&path, &config, &recently_compressed) {
                            pending
                                .lock()
                                .unwrap()
                                .insert(path, (Instant::now() + config.debounce, 0));
                        }
                    }
                }
            }
        }

        let now = Instant::now();
        let mut ready = Vec::new();
        {
            let mut map = pending.lock().unwrap();
            map.retain(|path, (due, attempt)| {
                if now >= *due {
                    ready.push((path.clone(), *attempt));
                    false
                } else {
                    true
                }
            });
        }

        for item in ready {
            let _ = job_tx.send(item);
        }

        {
            let mut recent = recently_compressed.lock().unwrap();
            recent.retain(|_, t| now.duration_since(*t) < Duration::from_secs(60));
        }

        thread::sleep(Duration::from_millis(500));
    }
}

fn should_consider(
    path: &Path,
    cfg: &AppConfig,
    recent: &Arc<Mutex<HashMap<PathBuf, Instant>>>,
) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if cfg.exclude_ext.contains(&ext.to_ascii_lowercase()) {
            return false;
        }
    }
    if let Some(t) = recent.lock().unwrap().get(path) {
        if t.elapsed() < Duration::from_secs(60) {
            return false;
        }
    }
    true
}

enum CompressOutcome {
    Compressed,
    Skipped,
    Locked,
}

fn try_compress(path: &Path, cfg: &AppConfig) -> CompressOutcome {
    let Ok(meta) = fs::metadata(path) else {
        return CompressOutcome::Skipped;
    };
    if !meta.is_file() || meta.len() < cfg.min_size_bytes {
        return CompressOutcome::Skipped;
    }

    let attrs = meta.file_attributes();
    let skip_mask = FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_SPARSE_FILE
        | FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

    if (attrs & skip_mask) != 0 {
        return CompressOutcome::Skipped;
    }

    // Open exclusively (share_mode = 0) to ensure no installer/process is using the file
    let file = match OpenOptions::new().read(true).write(true).share_mode(0).open(path) {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
            return CompressOutcome::Locked;
        }
        Err(e) => {
            debug!("Unable to open {}: {e}", path.display());
            return CompressOutcome::Skipped;
        }
    };

    let req = WofFileCompressionRequest {
        version: WOF_CURRENT_VERSION,
        provider: WOF_PROVIDER_FILE,
        algorithm: cfg.algorithm as u32,
        flags: 0,
    };

    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as HANDLE,
            FSCTL_SET_EXTERNAL_BACKING,
            &req as *const _ as *const c_void,
            std::mem::size_of::<WofFileCompressionRequest>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };

    if ok != 0 {
        info!("Compressed ({}): {}", cfg.algorithm.as_str(), path.display());
        CompressOutcome::Compressed
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_COMPRESSION_NOT_BENEFICIAL) {
            debug!("Compression not beneficial, skipped: {}", path.display());
        } else {
            warn!("WOF compression failed for {}: {err}", path.display());
        }
        CompressOutcome::Skipped
    }
}

fn install_service() -> windows_service::Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;

    let exe_path = std::env::current_exe().expect("Failed to resolve executable path");
    let service_info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe_path,
        launch_arguments: vec![],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };

    let service = manager.create_service(&service_info, ServiceAccess::CHANGE_CONFIG)?;
    service.set_description(
        "Automatically compresses new and modified files using Windows WOF compression",
    )?;
    Ok(())
}

fn uninstall_service() -> windows_service::Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service =
        manager.open_service(SERVICE_NAME, ServiceAccess::STOP | ServiceAccess::DELETE)?;
    let _ = service.stop();
    service.delete()?;
    Ok(())
}