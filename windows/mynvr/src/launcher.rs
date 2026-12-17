//! Starts and supervises MyNVR's core, go2rtc and the gateway.
//!
//! This replaces s6-overlay from the container image. The services run as
//! child processes and their output goes to s6 style logs. go2rtc is health
//! checked and restarted when it stops responding, and when the core exits
//! the whole stack is restarted, which is what the container's restart policy
//! does after Frigate halts the container.
//!
//! The launcher and the services run in a console without a window. The
//! console MyNVR is started from only shows their output, so closing it stops
//! MyNVR gracefully instead of ending every process in it, see console_main.
//! MyNVR.exe shows an icon next to the clock instead of a console.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::logs::{ServiceLog, archive_log};
use crate::paths::{Paths, exe_dir, paths};
use crate::settings::{load_config, lookup, read_gateway_settings};
use crate::win::{self, Handle};

// the timeout-kill of the s6 services
const FRIGATE_STOP_SECONDS: u64 = 120;
const GO2RTC_STOP_SECONDS: u64 = 30;
const GATEWAY_STOP_SECONDS: u64 = 15;

/// A run shorter than this counts as a failed start for the restart backoff
const MIN_HEALTHY_RUN_SECONDS: u64 = 30;
const MAX_RESTART_DELAY_SECONDS: u64 = 60;

const CREATE_SUSPENDED: u32 = 0x0000_0004;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Lines of output the console may fall behind by, for example while text
/// is selected in it, before it skips lines
const CONSOLE_BACKLOG_LINES: usize = 1000;

// names of the kernel objects that find a running launcher, in the Global
// namespace when the launcher may create it, so a launcher running as a
// scheduled task can be stopped from a user session
const INSTANCE_MUTEX: &str = "MyNVRWindowsLauncher";
const STOP_EVENT: &str = "MyNVRWindowsLauncherStop";
const NAMESPACES: [&str; 2] = ["Global\\", "Local\\"];

const GO2RTC_HEALTHCHECK: (&str, u16, &str) = ("127.0.0.1", 1984, "/api/streams");

/// The program of the console commands, MyNVRConsole.exe, also when the
/// windowless MyNVR.exe asks for it.
pub fn console_exe() -> String {
    let dir = exe_dir();
    let console = dir.join("MyNVRConsole.exe");

    if console.is_file() {
        return console.to_string_lossy().into_owned();
    }

    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "MyNVRConsole.exe".into())
}

/// A flag that threads wait on, which is set once.
#[derive(Default)]
pub struct StopFlag {
    set: Mutex<bool>,
    changed: Condvar,
}

impl StopFlag {
    pub fn set(&self) {
        *self.set.lock().unwrap() = true;
        self.changed.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *self.set.lock().unwrap()
    }

    /// Wait up to the timeout, true if the flag is set.
    pub fn wait(&self, timeout: Duration) -> bool {
        let guard = self.set.lock().unwrap();
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |set| !*set)
            .unwrap();
        *guard
    }
}

/// A supervised child process and everything it starts.
struct Service {
    name: String,
    log: Arc<ServiceLog>,
    stop_seconds: u64,
    stop_with_stdin: bool,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    started: Instant,
    returncode: Option<i32>,
    job: Option<Handle>,
    reader: Option<JoinHandle<()>>,
}

impl Service {
    fn new(name: &str, log: Arc<ServiceLog>, stop_seconds: u64, stop_with_stdin: bool) -> Self {
        Self {
            name: name.into(),
            log,
            stop_seconds,
            stop_with_stdin,
            child: None,
            stdin: None,
            started: Instant::now(),
            returncode: None,
            job: None,
            reader: None,
        }
    }

    fn start(&mut self, args: &[String], env: &HashMap<String, String>, cwd: &str) -> bool {
        let (reader, writer) = match io::pipe() {
            Ok(pipe) => pipe,
            Err(e) => {
                self.log
                    .write(&format!("[ERROR] Unable to start {}: {e}", self.name));
                return false;
            }
        };
        let stderr = match writer.try_clone() {
            Ok(w) => w,
            Err(e) => {
                self.log
                    .write(&format!("[ERROR] Unable to start {}: {e}", self.name));
                return false;
            }
        };
        let mut command = Command::new(&args[0]);
        command
            .args(&args[1..])
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .stdin(if self.stop_with_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(writer)
            .stderr(stderr)
            // suspended until it is in the job object, so nothing it starts
            // can escape the job
            .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.log
                    .write(&format!("[ERROR] Unable to start {}: {e}", self.name));
                return false;
            }
        };
        // the pipe ends of the child are closed here, so the reader sees
        // the end of the output once the child and its children exit
        drop(command);

        match win::create_kill_on_close_job().and_then(|job| {
            use std::os::windows::io::AsRawHandle;
            win::assign_to_job(&job, child.as_raw_handle())?;
            Ok(job)
        }) {
            Ok(job) => self.job = Some(job),
            Err(e) => self.log.write(&format!(
                "[WARNING] Unable to put {} in a job object: {e}",
                self.name
            )),
        }

        win::resume_process(&child);
        self.stdin = child.stdin.take();
        self.child = Some(child);
        self.returncode = None;
        self.started = Instant::now();
        let log = self.log.clone();
        self.reader = Some(
            thread::Builder::new()
                .name(format!("{}_log", self.name))
                .spawn(move || {
                    for line in BufReader::new(reader).split(b'\n') {
                        match line {
                            Ok(line) => log.write(&String::from_utf8_lossy(&line)),
                            Err(_) => break,
                        }
                    }
                })
                .expect("threads can be started"),
        );
        true
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };

        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                self.returncode = status.code();
                false
            }
            Err(_) => false,
        }
    }

    fn has_process(&self) -> bool {
        self.child.is_some()
    }

    fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if !self.running() {
                return true;
            }

            thread::sleep(Duration::from_millis(100));
        }

        !self.running()
    }

    fn stop(&mut self) {
        if self.child.is_none() {
            return;
        }

        if self.running() {
            if self.stop_with_stdin {
                self.stdin.take();
            } else if let Some(pid) = self.pid() {
                win::send_ctrl_break(pid);
            }

            if !self.wait_for_exit(Duration::from_secs(self.stop_seconds)) {
                self.log.write(&format!(
                    "[WARNING] {} did not stop within {} seconds, killing it",
                    self.name, self.stop_seconds
                ));
            }
        }

        // end the process and anything it started that is still running
        if let Some(job) = self.job.take() {
            win::terminate_job(&job);
        }

        if let Some(mut child) = self.child.take() {
            if !self.wait_for_exit_of(&mut child, Duration::from_secs(10)) {
                let _ = child.kill();
            }

            self.returncode = child.wait().ok().and_then(|s| s.code());
        }

        self.stdin = None;

        if let Some(reader) = self.reader.take() {
            // the output ends when the processes that hold the pipe have
            // exited, which the job made sure of
            let deadline = Instant::now() + Duration::from_secs(5);

            while !reader.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }

            if reader.is_finished() {
                let _ = reader.join();
            }
        }
    }

    fn wait_for_exit_of(&self, child: &mut Child, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        loop {
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                return true;
            }

            if Instant::now() >= deadline {
                return false;
            }

            thread::sleep(Duration::from_millis(100));
        }
    }
}

struct Launcher {
    paths: &'static Paths,
    stop: Arc<StopFlag>,
    logs: HashMap<&'static str, Arc<ServiceLog>>,
    frigate: Service,
    go2rtc: Service,
    gateway: Service,
    go2rtc_unhealthy: Arc<AtomicBool>,
    go2rtc_started: Arc<Mutex<Option<Instant>>>,
    env: HashMap<String, String>,
    next_start: HashMap<&'static str, Instant>,
    failures: HashMap<&'static str, u32>,
}

fn open_log(paths: &Paths, name: &str, echo: bool) -> Arc<ServiceLog> {
    let archived = archive_log(&paths.log_dir, name);
    let log = Arc::new(
        ServiceLog::open(&paths.log_dir, name, echo).unwrap_or_else(|e| {
            // the log directory is created before, this is a last resort
            eprintln!("Unable to open the {name} log: {e}");
            ServiceLog::open(&std::env::temp_dir().to_string_lossy(), name, echo)
                .expect("the temp directory is writable")
        }),
    );

    if let Err(e) = archived {
        log.write(&format!(
            "[WARNING] Unable to keep the log of the previous run: {e}"
        ));
    }

    log
}

impl Launcher {
    fn new(echo: bool, stop: Arc<StopFlag>) -> Self {
        let paths = paths();
        let _ = fs::create_dir_all(&paths.log_dir);
        let mut logs = HashMap::new();

        for name in ["frigate", "go2rtc", "nginx"] {
            logs.insert(name, open_log(paths, name, echo));
        }

        let frigate = Service::new("MyNVR", logs["frigate"].clone(), FRIGATE_STOP_SECONDS, true);
        let go2rtc = Service::new("go2rtc", logs["go2rtc"].clone(), GO2RTC_STOP_SECONDS, false);
        let gateway = Service::new("gateway", logs["nginx"].clone(), GATEWAY_STOP_SECONDS, true);

        Self {
            paths,
            stop,
            logs,
            frigate,
            go2rtc,
            gateway,
            go2rtc_unhealthy: Arc::new(AtomicBool::new(false)),
            go2rtc_started: Arc::new(Mutex::new(None)),
            env: environment(paths),
            next_start: HashMap::new(),
            failures: HashMap::new(),
        }
    }

    fn run(&mut self) -> i32 {
        self.prepare();
        self.start_healthcheck();
        let mut quick_failures = 0u32;

        while !self.stop.is_set() {
            self.start_stack();
            self.supervise();
            let run_time = self.frigate.uptime();
            self.stop_stack();

            if self.stop.is_set() {
                break;
            }

            let delay = if run_time < Duration::from_secs(MIN_HEALTHY_RUN_SECONDS) {
                quick_failures += 1;
                MAX_RESTART_DELAY_SECONDS.min(1 << quick_failures.min(6))
            } else {
                quick_failures = 0;
                1
            };

            self.logs["frigate"].write(&format!("[INFO] Restarting MyNVR in {delay} seconds..."));
            self.stop.wait(Duration::from_secs(delay));
        }

        for log in self.logs.values() {
            log.close();
        }

        0
    }

    fn prepare(&self) {
        let p = self.paths;

        for dir in [&p.config_dir, &p.cache_dir, &p.shm_dir, &p.log_dir] {
            let _ = fs::create_dir_all(dir);
        }

        // used by the healthcheck, left over if the last run did not stop cleanly
        let _ = fs::remove_file(p.stopping_flag_path());
    }

    /// LIBAVFORMAT_VERSION_MAJOR of the ffmpeg MyNVR will use.
    fn ffmpeg_version_major(&self) -> Option<String> {
        let config = load_config();
        let path = lookup(&config, &["ffmpeg", "path"])
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "default".into());
        let drive = Regex::new(r"^[A-Za-z]:[\\/]").unwrap();
        let base = if drive.is_match(&path) {
            path
        } else {
            self.paths.ffmpeg_dir.clone()
        };
        let binary = format!("{base}/bin/ffmpeg.exe");
        let output = Command::new(&binary)
            .arg("-version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        match output {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout);
                Regex::new(r"libavformat\W+(\d+)")
                    .unwrap()
                    .captures(&text)
                    .map(|c| c[1].to_string())
            }
            Err(e) => {
                self.logs["frigate"].write(&format!("[WARNING] Unable to run {binary}: {e}"));
                None
            }
        }
    }

    fn start_stack(&mut self) {
        self.next_start.clear();
        self.failures.clear();

        if let Some(version) = self.ffmpeg_version_major() {
            self.env.insert("LIBAVFORMAT_VERSION_MAJOR".into(), version);
        }

        self.start_go2rtc();
        self.logs["frigate"].write("[INFO] Starting MyNVR...");
        let args = vec![
            self.paths.python.clone(),
            "-u".into(),
            "-m".into(),
            "frigate".into(),
        ];
        self.frigate
            .start(&args, &self.env, &self.paths.install_dir);
        self.start_gateway();
    }

    /// Back off when a service keeps failing to start.
    fn schedule_restart(&mut self, name: &'static str, uptime: Option<Duration>) {
        let failures = self.failures.entry(name).or_insert(0);

        if uptime.is_some_and(|u| u >= Duration::from_secs(MIN_HEALTHY_RUN_SECONDS)) {
            *failures = 0;
        } else {
            *failures += 1;
        }

        let delay = MAX_RESTART_DELAY_SECONDS.min(1 << (*failures).min(6));
        self.next_start
            .insert(name, Instant::now() + Duration::from_secs(delay));
    }

    fn start_go2rtc(&mut self) {
        let log = self.logs["go2rtc"].clone();
        let p = self.paths;
        // the go2rtc config is built by Python, from MyNVR's config and with
        // its ffmpeg presets, in a process of its own like in the container
        let result = Command::new(&p.python)
            .args(["-m", "frigate_win.go2rtc_config"])
            .current_dir(&p.install_dir)
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        let output = match result {
            Ok(output) => output,
            Err(e) => {
                log.write(&format!("[ERROR] Unable to create the go2rtc config: {e}"));
                return;
            }
        };

        for line in String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).lines() {
            log.write(line);
        }

        let config_path = p.go2rtc_config_path();

        if !output.status.success() || !Path::new(&config_path).is_file() {
            log.write("[ERROR] Unable to create the go2rtc config, go2rtc was not started");
            return;
        }

        let override_binary = format!("{}/go2rtc.exe", p.config_dir);
        let binary = if Path::new(&override_binary).is_file() {
            log.write(&format!(
                "[WARN] Using go2rtc binary from '{override_binary}' instead of the embedded one"
            ));
            override_binary
        } else {
            format!("{}/windows/bin/go2rtc/go2rtc.exe", p.install_dir)
        };

        log.write("[INFO] Starting go2rtc...");
        // the HomeKit config is first, so go2rtc writes changes there
        let args = vec![
            binary,
            format!("-config={}/go2rtc_homekit.yml", p.config_dir),
            format!("-config={config_path}"),
        ];

        if self.go2rtc.start(&args, &self.env, &p.config_dir) {
            *self.go2rtc_started.lock().unwrap() = Some(Instant::now());
        }
    }

    fn start_gateway(&mut self) {
        let args = vec![
            console_exe(),
            "gateway".into(),
            "--stop-on-stdin-eof".into(),
        ];
        let install_dir = self.paths.install_dir.clone();
        self.gateway.start(&args, &self.env, &install_dir);
    }

    /// Watch the services until the core exits or the launcher stops.
    fn supervise(&mut self) {
        while !self.stop.wait(Duration::from_millis(500)) {
            if !self.frigate.running() {
                self.logs["frigate"].write(&format!(
                    "[INFO] Service MyNVR exited with code {}",
                    self.frigate
                        .returncode
                        .map_or("None".to_string(), |c| c.to_string())
                ));
                return;
            }

            let now = Instant::now();
            let due = |next_start: &HashMap<&str, Instant>, name| {
                next_start.get(name).is_none_or(|at| now >= *at)
            };

            if self.go2rtc_unhealthy.swap(false, Ordering::SeqCst) {
                self.stop_go2rtc();
                self.start_go2rtc();
            } else if !self.go2rtc.running() {
                if self.go2rtc.has_process() {
                    self.logs["go2rtc"].write(&format!(
                        "[ERROR] go2rtc exited with code {}",
                        self.go2rtc
                            .returncode
                            .map_or("None".to_string(), |c| c.to_string())
                    ));
                    let uptime = self.go2rtc.uptime();
                    self.schedule_restart("go2rtc", Some(uptime));
                    self.stop_go2rtc();
                } else if due(&self.next_start, "go2rtc") {
                    self.start_go2rtc();

                    if !self.go2rtc.running() {
                        self.schedule_restart("go2rtc", None);
                    }
                }
            }

            if !self.gateway.running() {
                if self.gateway.has_process() {
                    self.logs["nginx"].write(&format!(
                        "[ERROR] The gateway exited with code {}",
                        self.gateway
                            .returncode
                            .map_or("None".to_string(), |c| c.to_string())
                    ));
                    let uptime = self.gateway.uptime();
                    self.schedule_restart("gateway", Some(uptime));
                    self.gateway.stop();
                } else if due(&self.next_start, "gateway") {
                    self.start_gateway();
                }
            }
        }
    }

    fn stop_go2rtc(&mut self) {
        *self.go2rtc_started.lock().unwrap() = None;
        self.go2rtc.stop();
    }

    fn stop_stack(&mut self) {
        // in the reverse order of the s6 service dependencies
        self.gateway.stop();

        if self.frigate.has_process() {
            self.logs["frigate"].write("[INFO] Stopping MyNVR...");
        }

        self.frigate.stop();
        self.stop_go2rtc();
    }

    /// The go2rtc-healthcheck service.
    fn start_healthcheck(&self) {
        let stop = self.stop.clone();
        let unhealthy = self.go2rtc_unhealthy.clone();
        let started = self.go2rtc_started.clone();
        let log = self.logs["go2rtc"].clone();

        thread::Builder::new()
            .name("go2rtc_healthcheck".into())
            .spawn(move || {
                // give go2rtc some time to start before pinging it
                if stop.wait(Duration::from_secs(10)) {
                    return;
                }

                log.write("[INFO] Starting go2rtc healthcheck service...");

                while !stop.wait(Duration::from_secs(30)) {
                    let running_for = started.lock().unwrap().map(|s| s.elapsed());

                    if running_for.is_none_or(|t| t < Duration::from_secs(10)) {
                        continue;
                    }

                    if !http_ok(GO2RTC_HEALTHCHECK, Duration::from_secs(10))
                        && started.lock().unwrap().is_some()
                    {
                        log.write(
                            "[ERROR] The go2rtc service is not responding to ping, restarting...",
                        );
                        unhealthy.store(true, Ordering::SeqCst);
                    }
                }
            })
            .expect("threads can be started");
    }
}

/// Whether a GET request is answered with a success status.
pub fn http_ok((host, port, path): (&str, u16, &str), timeout: Duration) -> bool {
    let Ok(address) = format!("{host}:{port}").parse() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&address, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request =
        format!("GET {path} HTTP/1.0\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");

    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }

    let mut response = Vec::new();
    let _ = stream.take(64 * 1024 * 1024).read_to_end(&mut response);
    let status_line = response.split(|b| *b == b'\n').next().unwrap_or_default();
    let status = String::from_utf8_lossy(status_line);
    status
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .is_some_and(|code| (200..400).contains(&code))
}

fn environment(paths: &Paths) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    // MyNVR reads its config and other files with the default encoding
    env.insert("PYTHONUTF8".into(), "1".into());
    env.insert("PYTHONUNBUFFERED".into(), "1".into());
    // the launcher stops the core and the gateway by closing their stdin
    env.insert("FRIGATE_STOP_ON_STDIN_EOF".into(), "1".into());
    // the services find the same folders as the launcher
    env.insert("FRIGATE_INSTALL_DIR".into(), paths.install_dir.clone());
    let mut python_path = vec![
        paths.install_dir.clone(),
        format!("{}/windows", paths.install_dir),
    ];

    if let Some(existing) = env.get("PYTHONPATH").filter(|p| !p.is_empty()) {
        python_path.push(existing.clone());
    }

    env.insert("PYTHONPATH".into(), python_path.join(";"));
    env
}

/// Hold a named mutex so only one launcher runs.
///
/// Returns the mutex and the stop event in the same namespace, or None when a
/// launcher is already running.
fn single_instance() -> Option<(Handle, Handle)> {
    let attributes = win::security_attributes().ok();

    for namespace in NAMESPACES {
        let mutex =
            match win::create_mutex(attributes.as_ref(), &format!("{namespace}{INSTANCE_MUTEX}")) {
                // creating Global objects needs SeCreateGlobalPrivilege
                Err(_) => continue,
                Ok(None) => return None,
                Ok(Some(mutex)) => mutex,
            };

        let Ok(stop) = win::create_event(attributes.as_ref(), &format!("{namespace}{STOP_EVENT}"))
        else {
            continue;
        };

        // a stop requested before this launcher started is stale
        win::reset_event(&stop);
        return Some((mutex, stop));
    }

    None
}

/// Whether a launcher runs, or is still stopping.
pub fn launcher_running() -> bool {
    NAMESPACES
        .iter()
        .any(|ns| win::open_mutex(&format!("{ns}{INSTANCE_MUTEX}")).is_ok())
}

/// Ask a running launcher to stop MyNVR and wait until it has.
pub fn stop_main(wait_seconds: u64) -> i32 {
    let mut signaled = false;

    for namespace in NAMESPACES {
        match win::open_event(&format!("{namespace}{STOP_EVENT}")) {
            Ok(event) => {
                win::set_event(&event);
                signaled = true;
            }
            Err(e) if e.raw_os_error() == Some(win::ERROR_ACCESS_DENIED as i32) => {
                eprintln!("Access denied, stop MyNVR from an administrator prompt");
                return 1;
            }
            Err(_) => {}
        }
    }

    if !signaled {
        eprintln!("MyNVR is not running");
        return 1;
    }

    println!("Stopping MyNVR...");
    let deadline = Instant::now() + Duration::from_secs(wait_seconds);

    while launcher_running() {
        if Instant::now() > deadline {
            eprintln!("MyNVR is still stopping");
            return 1;
        }

        thread::sleep(Duration::from_millis(500));
    }

    println!("MyNVR stopped");
    0
}

/// Call a function from a new thread once stdin reaches its end, which is
/// how the parent of a launcher or a gateway stops it: Windows has no SIGTERM
/// that a parent can send.
pub fn call_when_stdin_closes(callback: impl FnOnce() + Send + 'static) {
    thread::Builder::new()
        .name("stdin_watch".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buffer = [0u8; 1024];

            while matches!(stdin.read(&mut buffer), Ok(n) if n > 0) {}

            callback();
        })
        .expect("threads can be started");
}

static CTRL_STOP: Mutex<Option<Arc<StopFlag>>> = Mutex::new(None);

unsafe extern "system" fn on_console_ctrl(_: u32) -> i32 {
    if let Ok(guard) = CTRL_STOP.lock()
        && let Some(stop) = guard.as_ref()
    {
        stop.set();
    }

    1
}

/// Set the flag on Ctrl+C and Ctrl+Break, instead of exiting.
fn stop_on_ctrl_c(stop: Arc<StopFlag>) {
    *CTRL_STOP.lock().unwrap() = Some(stop);
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_ctrl), 1);
    }
}

/// Run the launcher, normally in the console console_main created for it.
pub fn main(stop_on_stdin_eof: bool) -> i32 {
    win::ensure_console();
    let echo = true;
    let Some((_mutex, stop_event)) = single_instance() else {
        eprintln!("MyNVR is already running or still stopping");
        return 1;
    };

    // services die with the launcher, even when it is killed
    win::kill_children_on_exit();
    let stop = Arc::new(StopFlag::default());
    let mut launcher = Launcher::new(echo, stop.clone());
    stop_on_ctrl_c(stop.clone());

    {
        let stop = stop.clone();
        let log = launcher.logs["frigate"].clone();
        thread::Builder::new()
            .name("stop_event".into())
            .spawn(move || {
                while !stop.is_set() {
                    if win::wait(&stop_event, 1000) {
                        log.write("[INFO] Stop requested");
                        stop.set();
                        return;
                    }
                }
            })
            .expect("threads can be started");
    }

    if stop_on_stdin_eof {
        let stop = stop.clone();
        let log = launcher.logs["frigate"].clone();
        // the console or the tray closes stdin, or exits, to stop MyNVR
        call_when_stdin_closes(move || {
            if !stop.is_set() {
                log.write("[INFO] Stop requested");
                stop.set();
            }
        });
    }

    println!(
        "Starting MyNVR. The web UI will be at {}, press Ctrl+C or close this window to stop.",
        read_gateway_settings().web_ui_url()
    );
    let _ = io::stdout().flush();
    launcher.run()
}

/// The command that runs a launcher which stops when its stdin closes.
pub fn launcher_command() -> Vec<String> {
    vec![console_exe(), "run".into(), "--stop-on-stdin-eof".into()]
}

/// Start a launcher in a new console without a window.
///
/// The services share that console, so none of them opens a window. The
/// stdin of the launcher is a pipe, closing it stops the launcher.
pub fn start_hidden(
    args: &[String],
    show_output: bool,
) -> io::Result<(Child, Option<io::PipeReader>)> {
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .stdin(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    if !show_output {
        command.stdout(Stdio::null()).stderr(Stdio::null());
        return Ok((command.spawn()?, None));
    }

    let (reader, writer) = io::pipe()?;
    command.stdout(writer.try_clone()?).stderr(writer);
    let child = command.spawn()?;
    // closes the ends of the pipe the launcher got, so the output ends
    // when it exits
    drop(command);
    Ok((child, Some(reader)))
}

/// Run a launcher in a new console without a window and show its output.
///
/// Ctrl+C and Ctrl+Break close the stdin of the launcher, which stops it.
/// Returns the exit code of the launcher.
pub fn run_with_console(args: &[String]) -> i32 {
    let (mut child, output) = match start_hidden(args, true) {
        Ok(started) => started,
        Err(e) => {
            eprintln!("Unable to start MyNVR: {e}");
            return 1;
        }
    };
    let stop = Arc::new(StopFlag::default());
    stop_on_ctrl_c(stop.clone());
    let mut threads = Vec::new();

    if let Some(reader) = output {
        let (lines, received): (SyncSender<Vec<u8>>, _) = mpsc::sync_channel(CONSOLE_BACKLOG_LINES);
        threads.push(thread::spawn(move || {
            for line in BufReader::new(reader).split(b'\n') {
                let Ok(line) = line else { break };
                // the console blocks writing while text is selected in it,
                // which must not hold up the launcher, the log files have
                // every line
                let _ = lines.try_send(line);
            }
        }));
        threads.push(thread::spawn(move || {
            loop {
                match received.recv_timeout(Duration::from_millis(500)) {
                    Ok(line) => {
                        let mut stdout = io::stdout().lock();
                        let _ = stdout.write_all(&line);
                        let _ = stdout.write_all(b"\n");
                        let _ = stdout.flush();
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }));
    }

    let code = loop {
        if stop.is_set() {
            child.stdin.take();
        }

        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {}
            Err(_) => break 1,
        }

        thread::sleep(Duration::from_millis(200));
    };

    child.stdin.take();

    for thread in threads {
        let deadline = Instant::now() + Duration::from_secs(5);

        while !thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
    }

    code
}

/// Start the launcher in a console of its own and show its output.
///
/// Closing a console window ends every process attached to it within a few
/// seconds, too soon for MyNVR to stop cleanly. Only this process stays in
/// the console MyNVR is started from. The launcher stops MyNVR when this
/// process closes its stdin after Ctrl+C, and also when this process exits
/// because its window was closed or it was ended.
pub fn console_main() -> i32 {
    run_with_console(&launcher_command())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_flag_wakes_waiters() {
        let flag = Arc::new(StopFlag::default());
        assert!(!flag.wait(Duration::from_millis(10)));
        let setter = flag.clone();
        let thread = thread::spawn(move || setter.set());
        assert!(flag.wait(Duration::from_secs(5)));
        thread.join().unwrap();
    }

    #[test]
    fn environment_for_the_services() {
        let env = environment(paths());
        assert_eq!(env["PYTHONUTF8"], "1");
        assert_eq!(env["FRIGATE_STOP_ON_STDIN_EOF"], "1");
        assert!(env["PYTHONPATH"].starts_with(&paths().install_dir));
    }

    #[test]
    fn http_ok_is_false_without_a_server() {
        assert!(!http_ok(("127.0.0.1", 1, "/"), Duration::from_millis(200)));
    }
}
