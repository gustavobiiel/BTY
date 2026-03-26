/// BTY — Process Watchdog with Auto-Respawn
/// Rust-powered. Zero dependencies. Windows 10/11.
///
/// Monitors any process, kills it on hang, respawns automatically.
/// Two modes:
///   - PID poll (default): detects process death, respawns instantly.
///   - Heartbeat file: detects hangs via stale file, kills + respawns.
///
/// Usage:
///   bty "python script.py"
///   bty --heartbeat-file %TEMP%\alive.txt --timeout 15 "node server.js"
///   bty --timeout 30 "ollama serve"
///
/// Built by Gustavo Gabriel / BTY Technology.
/// Job Object with KILL_ON_JOB_CLOSE guarantees full process tree cleanup.

use std::ffi::c_void;
use std::fs;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ===========================================================================
// FFI: KERNEL32.DLL BINDINGS (ZERO DEPENDENCIES)
// ===========================================================================

type HANDLE = *mut c_void;
type DWORD = u32;
type BOOL = i32;

const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x00002000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
const CREATE_NO_WINDOW: u32 = 0x08000000;

extern "system" {
    fn CreateJobObjectW(lpJobAttributes: *mut c_void, lpName: *const u16) -> HANDLE;
    fn SetInformationJobObject(
        hJob: HANDLE,
        JobObjectInformationClass: u32,
        lpJobObjectInformation: *mut c_void,
        cbJobObjectInformationLength: u32,
    ) -> BOOL;
    fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
}

#[repr(C)]
#[allow(non_snake_case)]
struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    pub PerProcessUserTimeLimit: i64,
    pub PerJobUserTimeLimit: i64,
    pub LimitFlags: DWORD,
    pub MinimumWorkingSetSize: usize,
    pub MaximumWorkingSetSize: usize,
    pub ActiveProcessLimit: DWORD,
    pub Affinity: usize,
    pub PriorityClass: DWORD,
    pub SchedulingClass: DWORD,
}

#[repr(C)]
#[allow(non_snake_case)]
struct IO_COUNTERS {
    ReadOperationCount: u64,
    WriteOperationCount: u64,
    OtherOperationCount: u64,
    ReadTransferCount: u64,
    WriteTransferCount: u64,
    OtherTransferCount: u64,
}

#[repr(C)]
#[allow(non_snake_case)]
struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    pub BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION,
    pub IoInfo: IO_COUNTERS,
    pub ProcessMemoryLimit: usize,
    pub JobMemoryLimit: usize,
    pub PeakProcessMemoryUsed: usize,
    pub PeakJobMemoryUsed: usize,
}

// ===========================================================================
// RAII JOB OBJECT HANDLE
// ===========================================================================

struct SafeJobHandle {
    handle: HANDLE,
}

impl SafeJobHandle {
    fn new() -> Result<Self, String> {
        unsafe {
            let handle = CreateJobObjectW(ptr::null_mut(), ptr::null());
            if handle.is_null() {
                return Err("Failed to create Job Object".to_string());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let result = SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if result == 0 {
                CloseHandle(handle);
                return Err("Failed to set Job Object limits".to_string());
            }
            Ok(SafeJobHandle { handle })
        }
    }

    fn assign_process(&self, process_handle: HANDLE) -> Result<(), String> {
        unsafe {
            if AssignProcessToJobObject(self.handle, process_handle) == 0 {
                return Err("Failed to assign process to Job Object".to_string());
            }
            Ok(())
        }
    }
}

impl Drop for SafeJobHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

// ===========================================================================
// CLI CONFIGURATION
// ===========================================================================

struct Config {
    /// The command to run (e.g. "python script.py", "ollama serve")
    command: Vec<String>,
    /// Heartbeat file path (None = PID poll mode only)
    heartbeat_file: Option<PathBuf>,
    /// Seconds without heartbeat update before killing process
    timeout_secs: u64,
    /// Check interval in milliseconds
    check_interval_ms: u64,
    /// Maximum backoff between respawns
    max_backoff_secs: u64,
    /// Seconds of stability before resetting backoff
    stability_secs: u64,
    /// Hide the child process window (Windows-specific)
    no_window: bool,
    /// Maximum number of respawns (0 = infinite)
    max_respawns: u64,
}

impl Config {
    fn default() -> Self {
        Config {
            command: Vec::new(),
            heartbeat_file: None,
            timeout_secs: 10,
            check_interval_ms: 1_000,
            max_backoff_secs: 16,
            stability_secs: 60,
            no_window: false,
            max_respawns: 0,
        }
    }
}

fn print_usage() {
    eprintln!(
r#"BTY — Process Watchdog with Auto-Respawn
Rust-powered. Zero dependencies. Keeps your process alive.

USAGE:
    bty [OPTIONS] <COMMAND...>

EXAMPLES:
    bty python script.py
    bty --timeout 30 ollama serve
    bty --heartbeat-file alive.txt --timeout 15 python worker.py
    bty --no-window --max-respawns 5 node server.js

OPTIONS:
    --heartbeat-file <PATH>   Monitor this file for freshness.
                              Process is killed if file isn't updated
                              within --timeout seconds.
                              Default: PID poll only (no hang detection).

    --timeout <SECS>          Seconds before stale heartbeat triggers kill.
                              Only used with --heartbeat-file.
                              Default: 10

    --check-interval <MS>     How often to check process health (ms).
                              Default: 1000

    --max-backoff <SECS>      Maximum delay between respawns.
                              Default: 16

    --stability <SECS>        Seconds of uptime to reset backoff to 1s.
                              Default: 60

    --max-respawns <N>        Stop after N respawns (0 = infinite).
                              Default: 0

    --no-window               Hide the child process window (Windows).

    --help                    Show this message.
    --version                 Show version.

BEHAVIOR:
    PID Poll Mode (default):
      Detects process death instantly via OS. Respawns automatically.
      Cannot detect hangs (process alive but stuck).

    Heartbeat File Mode (--heartbeat-file):
      Your process writes a timestamp to a file periodically.
      BTY checks the file's modification time.
      If stale beyond --timeout, BTY kills and respawns.
      Also detects process death like PID poll mode.

    Job Object (Windows):
      BTY uses KILL_ON_JOB_CLOSE to guarantee that if BTY itself
      crashes, the OS kills the child process tree automatically.
      No orphans. No zombies."#
    );
}

fn parse_args() -> Config {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = Config::default();
    let mut i = 0;

    if args.is_empty() {
        print_usage();
        std::process::exit(0);
    }

    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                eprintln!("bty 0.1.0");
                std::process::exit(0);
            }
            "--heartbeat-file" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("[BTY] ERROR: --heartbeat-file requires a path argument.");
                    std::process::exit(1);
                }
                config.heartbeat_file = Some(PathBuf::from(&args[i]));
            }
            "--timeout" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("[BTY] ERROR: --timeout requires a number.");
                    std::process::exit(1);
                }
                config.timeout_secs = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("[BTY] ERROR: --timeout must be a positive integer.");
                    std::process::exit(1);
                });
            }
            "--check-interval" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("[BTY] ERROR: --check-interval requires a number.");
                    std::process::exit(1);
                }
                config.check_interval_ms = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("[BTY] ERROR: --check-interval must be a positive integer.");
                    std::process::exit(1);
                });
            }
            "--max-backoff" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("[BTY] ERROR: --max-backoff requires a number.");
                    std::process::exit(1);
                }
                config.max_backoff_secs = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("[BTY] ERROR: --max-backoff must be a positive integer.");
                    std::process::exit(1);
                });
            }
            "--stability" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("[BTY] ERROR: --stability requires a number.");
                    std::process::exit(1);
                }
                config.stability_secs = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("[BTY] ERROR: --stability must be a positive integer.");
                    std::process::exit(1);
                });
            }
            "--max-respawns" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("[BTY] ERROR: --max-respawns requires a number.");
                    std::process::exit(1);
                }
                config.max_respawns = args[i].parse().unwrap_or_else(|_| {
                    eprintln!("[BTY] ERROR: --max-respawns must be a positive integer.");
                    std::process::exit(1);
                });
            }
            "--no-window" => {
                config.no_window = true;
            }
            _other => {
                // Everything from here on is the command
                config.command = args[i..].to_vec();
                break;
            }
        }
        i += 1;
    }

    if config.command.is_empty() {
        eprintln!("[BTY] ERROR: No command specified. Run 'bty --help' for usage.");
        std::process::exit(1);
    }

    if config.heartbeat_file.is_none() && config.timeout_secs != 10 {
        eprintln!(
            "[BTY] WARN: --timeout is only effective with --heartbeat-file. \
             Without it, BTY only detects process death (PID poll)."
        );
    }

    config
}

// ===========================================================================
// UTILITIES
// ===========================================================================

/// Returns HH:MM:SS wall clock string for logs.
fn wall_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

/// Checks how many seconds since the heartbeat file was last modified.
/// Returns None if the file doesn't exist or can't be read.
fn heartbeat_file_age(path: &PathBuf) -> Option<f64> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?;
    Some(age.as_secs_f64())
}

// ===========================================================================
// MAIN — LIFECYCLE LOOP
// ===========================================================================

fn main() {
    let config = parse_args();

    let program = &config.command[0];
    let args = &config.command[1..];

    let mode_str = match &config.heartbeat_file {
        Some(path) => format!("heartbeat file ({})", path.display()),
        None => "PID poll (death detection only)".to_string(),
    };

    eprintln!(
        "[{}] [BTY] Starting watchdog",
        wall_timestamp(),
    );
    eprintln!(
        "[{}] [BTY] Command: {}",
        wall_timestamp(),
        config.command.join(" "),
    );
    eprintln!(
        "[{}] [BTY] Mode: {}",
        wall_timestamp(),
        mode_str,
    );
    eprintln!(
        "[{}] [BTY] Timeout: {}s | Poll: {}ms | Max backoff: {}s | Stability: {}s",
        wall_timestamp(),
        config.timeout_secs,
        config.check_interval_ms,
        config.max_backoff_secs,
        config.stability_secs,
    );
    if config.max_respawns > 0 {
        eprintln!(
            "[{}] [BTY] Max respawns: {}",
            wall_timestamp(),
            config.max_respawns,
        );
    }

    let mut backoff_secs: u64 = 1;
    let mut respawn_count: u64 = 0;

    // ===== Lifecycle loop: spawn -> monitor -> kill/detect -> backoff =====
    loop {
        eprintln!(
            "[{}] [BTY] Spawning: {} {}",
            wall_timestamp(),
            program,
            args.join(" "),
        );

        // --- Job Object RAII ---
        let job_guard = match SafeJobHandle::new() {
            Ok(job) => {
                eprintln!(
                    "[{}] [BTY] [OK] Job Object created (KILL_ON_JOB_CLOSE active)",
                    wall_timestamp(),
                );
                job
            }
            Err(e) => {
                eprintln!(
                    "[{}] [BTY] FATAL: {} -- shutting down",
                    wall_timestamp(),
                    e,
                );
                std::process::exit(1);
            }
        };

        // --- Spawn child process ---
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        if config.no_window {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().unwrap_or_else(|e| {
            eprintln!(
                "[{}] [BTY] FATAL: could not start '{}': {}",
                wall_timestamp(),
                program,
                e,
            );
            std::process::exit(1);
        });

        let child_pid = child.id();

        // --- Lock child in Job Object ---
        let raw_handle = child.as_raw_handle() as HANDLE;
        if let Err(e) = job_guard.assign_process(raw_handle) {
            eprintln!(
                "[{}] [BTY] FATAL: {} (PID {}) -- killing and shutting down",
                wall_timestamp(),
                e,
                child_pid,
            );
            let _ = child.kill();
            let _ = child.wait();
            std::process::exit(1);
        }

        eprintln!(
            "[{}] [BTY] [OK] Process running (PID {}) -- locked in Job Object",
            wall_timestamp(),
            child_pid,
        );

        let spawn_time = Instant::now();
        let mut stability_reset_done = false;

        // ----- Inner monitoring loop -----
        let exit_reason;
        loop {
            thread::sleep(Duration::from_millis(config.check_interval_ms));

            // --- Stability reset ---
            if !stability_reset_done
                && spawn_time.elapsed() >= Duration::from_secs(config.stability_secs)
            {
                if backoff_secs > 1 {
                    eprintln!(
                        "[{}] [BTY] [OK] Stable for >{}s -- backoff reset to 1s (was {}s)",
                        wall_timestamp(),
                        config.stability_secs,
                        backoff_secs,
                    );
                }
                backoff_secs = 1;
                stability_reset_done = true;
            }

            // --- Self-Healing: detect external death via try_wait ---
            match child.try_wait() {
                Ok(Some(status)) => {
                    eprintln!(
                        "[{}] [BTY] [WARN] Process (PID {}) exited -- status: {}",
                        wall_timestamp(),
                        child_pid,
                        status,
                    );
                    exit_reason = "exited";
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!(
                        "[{}] [BTY] Error checking process status: {}",
                        wall_timestamp(),
                        e,
                    );
                    exit_reason = "error";
                    break;
                }
            }

            // --- Heartbeat file timeout check ---
            if let Some(ref hb_path) = config.heartbeat_file {
                match heartbeat_file_age(hb_path) {
                    Some(age) if age >= config.timeout_secs as f64 => {
                        eprintln!(
                            "[{}] [BTY] [WARN] TIMEOUT: heartbeat file stale for {:.1}s (limit={}s) -- killing PID {}",
                            wall_timestamp(),
                            age,
                            config.timeout_secs,
                            child_pid,
                        );
                        exit_reason = "timeout";
                        break;
                    }
                    None => {
                        // File doesn't exist yet — could be starting up.
                        // Only kill if we've been waiting longer than timeout.
                        if spawn_time.elapsed() >= Duration::from_secs(config.timeout_secs * 2) {
                            eprintln!(
                                "[{}] [BTY] [WARN] Heartbeat file not found after {}s -- killing PID {}",
                                wall_timestamp(),
                                spawn_time.elapsed().as_secs(),
                                child_pid,
                            );
                            exit_reason = "no heartbeat file";
                            break;
                        }
                    }
                    _ => {} // File is fresh, all good
                }
            }
        }

        // ----- Cleanup: anti-deadlock sequence -----
        // 1. Drop Job Object -> OS kills process tree (KILL_ON_JOB_CLOSE)
        drop(job_guard);
        // 2. Signal kill to Child struct (no-op if already dead)
        let _ = child.kill();
        // 3. Collect exit status, close OS handles
        let _ = child.wait();

        respawn_count += 1;

        // --- Max respawns check ---
        if config.max_respawns > 0 && respawn_count >= config.max_respawns {
            eprintln!(
                "[{}] [BTY] Max respawns reached ({}/{}). Shutting down.",
                wall_timestamp(),
                respawn_count,
                config.max_respawns,
            );
            std::process::exit(1);
        }

        // ----- Exponential Backoff -----
        eprintln!(
            "[{}] [BTY] Respawn #{} in {}s (reason: {})...",
            wall_timestamp(),
            respawn_count,
            backoff_secs,
            exit_reason,
        );
        thread::sleep(Duration::from_secs(backoff_secs));
        backoff_secs = (backoff_secs * 2).min(config.max_backoff_secs);
    }
}
