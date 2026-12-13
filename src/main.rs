#![recursion_limit="512"]
#![warn(rust_2018_idioms)]

use chrono::Local;
use std::sync::Arc;
use std::collections::BTreeMap;
use std::time::Duration;
use std::path::PathBuf;
use std::path::Path;
use log::*;
use argh::FromArgs;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod tcp;
mod udp;
mod dns;
use rproxy::{Proxy, Settings};

/// Return a per-user runtime directory for the PID / reload files, verified to
/// be owned by the current user and inaccessible to other local users.
///
/// A shared world-writable temp dir (e.g. `/tmp`) must never be used on Unix:
/// another local user could pre-position a PID file and induce us to signal an
/// arbitrary process on `-s reload`. We prefer `$XDG_RUNTIME_DIR` and otherwise
/// create a `rproxy-<uid>` subdirectory with mode 0700, refusing to use either
/// unless it is owned by us and not group/other accessible.
#[cfg(unix)]
fn runtime_dir() -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let euid = nix::unistd::geteuid().as_raw();

    let verify = |p: &Path| -> std::io::Result<()> {
        // lstat, so a symlink is rejected rather than followed.
        let meta = std::fs::symlink_metadata(p)?;
        if !meta.is_dir() {
            return Err(Error::other(format!("{} is not a directory", p.display())));
        }
        if meta.uid() != euid {
            return Err(Error::new(ErrorKind::PermissionDenied,
                format!("{} is not owned by uid {}", p.display(), euid)));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(Error::new(ErrorKind::PermissionDenied,
                format!("{} is accessible to other users (mode {:o})",
                    p.display(), meta.mode() & 0o7777)));
        }
        Ok(())
    };

    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir);
        if p.is_absolute() && verify(&p).is_ok() {
            return Ok(p);
        }
    }

    let dir = std::env::temp_dir().join(format!("rproxy-{}", euid));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    verify(&dir)?;
    Ok(dir)
}

#[cfg(not(unix))]
fn runtime_dir() -> std::io::Result<PathBuf> {
    Ok(std::env::temp_dir())
}

fn pid_file_path() -> std::io::Result<PathBuf> {
    Ok(runtime_dir()?.join("rproxy.pid"))
}

fn reload_signal_path() -> std::io::Result<PathBuf> {
    Ok(runtime_dir()?.join("rproxy.reload"))
}

#[allow(dead_code)]
#[derive(FromArgs)]
#[argh(description = "rproxy is a platform independent UDP TCP high performance async proxy")]
struct Options {
    /// remote service endpoint (UDP & TCP)
    #[argh(option, short='r', default="\"\".to_string()")]
    remote: String,
    /// local endpoint to be binded by rproxy
    #[argh(option, short='b', default="\"\".to_string()")]
    bind: String,
    /// protocol of the remote service(UDP|TCP)
    #[argh(option, short='p', default="\"UDP\".to_string()")]
    protocol: String,
    /// set logger level to debug or not
    #[argh(switch, short='d')]
    debug: bool,

    /// logger settings rotating etc...
    #[argh(option, short = 'l', default = "\"rproxy.logger.yaml\".to_string()")]
    logger_settings: String,

    /// configuration for multiple proxy instances
    #[argh(option, short = 'c')]
    config: Option<PathBuf>,

    /// send signal to running rproxy process (reload)
    #[argh(option, short = 's')]
    signal: Option<String>,

    /// max concurrent TCP connections (default: 1024)
    #[argh(option)]
    max_connections: Option<usize>,

    /// max concurrent UDP client tunnels (default: 1024)
    #[argh(option)]
    max_client_tunnels: Option<usize>,

    /// TCP keepalive idle time in seconds (default: 60)
    #[argh(option)]
    keepalive_idle: Option<u64>,

    /// TCP keepalive probe interval in seconds (default: 30)
    #[argh(option)]
    keepalive_interval: Option<u64>,
}

static MY_LOGGER: MyLogger = MyLogger;

struct MyLogger;

impl log::Log for MyLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            println!("[{}][{}] - {}", record.level(), Local::now(), record.args());
        }
    }
    fn flush(&self) {}
}

fn build_settings(options: &Options, base: Settings) -> Settings {
    Settings {
        max_connections: options.max_connections.unwrap_or(base.max_connections),
        max_client_tunnels: options.max_client_tunnels.unwrap_or(base.max_client_tunnels),
        keepalive_idle: options.keepalive_idle.unwrap_or(base.keepalive_idle),
        keepalive_interval: options.keepalive_interval.unwrap_or(base.keepalive_interval),
    }
}

fn write_pid_file() {
    let path = match pid_file_path() {
        Ok(p) => p,
        Err(e) => {
            warn!("Refusing to write PID file: no secure runtime directory: {}", e);
            return;
        }
    };
    let pid = std::process::id();

    #[cfg(unix)]
    let result = {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut f| f.write_all(pid.to_string().as_bytes()))
    };

    #[cfg(not(unix))]
    let result = std::fs::write(&path, pid.to_string());

    if let Err(e) = result {
        warn!("Failed to write PID file {}: {}", path.display(), e);
    } else {
        info!("PID {} written to {}", pid, path.display());
    }
}

fn remove_pid_file() {
    if let Ok(p) = pid_file_path() {
        let _ = std::fs::remove_file(p);
    }
    if let Ok(p) = reload_signal_path() {
        let _ = std::fs::remove_file(p);
    }
}

fn send_reload_signal() {
    let pid_path = match pid_file_path() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Cannot locate a secure runtime directory: {}", e);
            std::process::exit(1);
        }
    };

    // The PID file lives in a per-user 0700 directory, but verify the file
    // itself is a regular file owned by us and not writable by other users
    // before trusting its contents — defence in depth against being induced to
    // signal an attacker-chosen process.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = nix::unistd::geteuid().as_raw();
        match std::fs::symlink_metadata(&pid_path) {
            Ok(meta) => {
                if !meta.is_file() {
                    eprintln!("Refusing to use PID file {}: not a regular file", pid_path.display());
                    std::process::exit(1);
                }
                if meta.uid() != euid {
                    eprintln!("Refusing to use PID file {}: not owned by uid {}", pid_path.display(), euid);
                    std::process::exit(1);
                }
                if meta.mode() & 0o022 != 0 {
                    eprintln!("Refusing to use PID file {}: writable by other users", pid_path.display());
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("Failed to stat PID file {}: {}. Is rproxy running?", pid_path.display(), e);
                std::process::exit(1);
            }
        }
    }

    // Verify rproxy is running by checking PID file
    match std::fs::read_to_string(&pid_path) {
        Ok(content) => {
            match content.trim().parse::<u32>() {
                Ok(pid) => {
                    // On Unix, send SIGHUP directly
                    #[cfg(unix)]
                    {
                        // On Linux, confirm the target is actually an rproxy
                        // process before signalling, so a stale or foreign PID
                        // is never signalled.
                        #[cfg(target_os = "linux")]
                        {
                            let comm_path = format!("/proc/{}/comm", pid);
                            match std::fs::read_to_string(&comm_path) {
                                Ok(comm) => {
                                    if comm.trim() != "rproxy" {
                                        eprintln!("Refusing to signal PID {}: not an rproxy process (comm={:?})",
                                            pid, comm.trim());
                                        std::process::exit(1);
                                    }
                                }
                                Err(_) => {
                                    eprintln!("rproxy (PID {}) does not appear to be running", pid);
                                    std::process::exit(1);
                                }
                            }
                        }

                        use nix::sys::signal::{kill, Signal};
                        use nix::unistd::Pid;
                        match kill(Pid::from_raw(pid as i32), Signal::SIGHUP) {
                            Ok(()) => {
                                println!("Reload signal sent to rproxy (PID {})", pid);
                            }
                            Err(e) => {
                                eprintln!("Failed to send signal to PID {}: {}", pid, e);
                                std::process::exit(1);
                            }
                        }
                    }

                    // On Windows (or fallback), write a signal file that the running process polls
                    #[cfg(not(unix))]
                    {
                        let signal_path = match reload_signal_path() {
                            Ok(p) => p,
                            Err(e) => {
                                eprintln!("Cannot locate runtime directory: {}", e);
                                std::process::exit(1);
                            }
                        };
                        match std::fs::write(&signal_path, "reload") {
                            Ok(()) => {
                                println!("Reload signal written for rproxy (PID {})", pid);
                            }
                            Err(e) => {
                                eprintln!("Failed to write reload signal file: {}", e);
                                std::process::exit(1);
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Invalid PID in {}: {}", pid_path.display(), e);
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("Failed to read PID file {}: {}. Is rproxy running?", pid_path.display(), e);
            std::process::exit(1);
        }
    }
}

/// Identity of a running proxy: a TCP and a UDP proxy may share one bind address, so the
/// protocol is part of the key. The protocol is the *effective* one: exactly "UDP" selects the
/// UDP relay and anything else the TCP relay (unchanged CLI/config semantics).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ProxyKey {
    protocol: &'static str,
    bind: String,
}

impl ProxyKey {
    fn of(proxy: &Proxy) -> ProxyKey {
        ProxyKey { protocol: effective_protocol(&proxy.protocol), bind: proxy.bind.clone() }
    }
}

impl std::fmt::Display for ProxyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.protocol, self.bind)
    }
}

fn effective_protocol(p: &str) -> &'static str {
    if p == "UDP" { "UDP" } else { "TCP" }
}

/// The configured proxies keyed by (protocol, bind). For a duplicated key the first entry wins
/// (it is the one that binds the socket); the others are returned for a warning.
fn desired_proxies(proxies: &[Proxy]) -> (BTreeMap<ProxyKey, Proxy>, Vec<Proxy>) {
    let mut map = BTreeMap::new();
    let mut dups = Vec::new();
    for p in proxies {
        let key = ProxyKey::of(p);
        if let std::collections::btree_map::Entry::Vacant(e) = map.entry(key) {
            e.insert(p.clone());
        } else {
            dups.push(p.clone());
        }
    }
    (map, dups)
}

/// What a reload does: stop removed or changed proxies, then start new or changed ones.
/// Unchanged proxies (same key, same remote) keep running with their live sessions.
#[derive(Debug, Default)]
struct ReloadPlan {
    stop: Vec<ProxyKey>,
    start: Vec<Proxy>,
    keep: Vec<ProxyKey>,
}

fn plan_reload(running: &BTreeMap<ProxyKey, Proxy>, desired: &BTreeMap<ProxyKey, Proxy>) -> ReloadPlan {
    let mut plan = ReloadPlan::default();
    for (key, old) in running {
        match desired.get(key) {
            Some(new) if new.remote == old.remote => plan.keep.push(key.clone()),
            _ => plan.stop.push(key.clone()),
        }
    }
    for (key, new) in desired {
        if !plan.keep.contains(key) {
            plan.start.push(new.clone());
        }
    }
    plan
}

struct ProxyTask {
    handle: JoinHandle<()>,
    cancel: CancellationToken,
    proxy: Proxy,
}

const RESTART_BACKOFF_MIN: Duration = Duration::from_secs(1);
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A run at least this long counts as healthy: the next failure restarts after the minimum delay.
const RESTART_STABLE_AFTER: Duration = Duration::from_secs(60);

fn panic_message(e: tokio::task::JoinError) -> String {
    match e.try_into_panic() {
        Ok(payload) => {
            if let Some(s) = payload.downcast_ref::<&str>() {
                s.to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            }
        }
        Err(e) => format!("{}", e),
    }
}

/// Run one proxy under supervision until `cancel` fires.
///
/// The proxy future runs in its own task, so a panic is caught here instead of silently ending
/// the listener while the process lives on. Any end that was not requested by `cancel` (panic,
/// error, or an unexpected return) is logged at error level and the proxy is started again after
/// a capped exponential backoff. The proxy is restarted in-process rather than by exiting:
/// exiting would reset every live session of every other listener of the process, while the
/// failed listener's own sockets were already released by the unwinding task.
async fn supervise<F, Fut>(name: String, cancel: CancellationToken, mut make: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), std::io::Error>> + Send + 'static,
{
    let mut backoff = RESTART_BACKOFF_MIN;
    loop {
        let started = tokio::time::Instant::now();
        let result = tokio::spawn(make()).await;
        if cancel.is_cancelled() {
            break;
        }
        match result {
            Ok(Ok(())) => error!("[supervisor] proxy {} stopped unexpectedly", name),
            Ok(Err(e)) => error!("[supervisor] proxy {} failed: {}", name, e),
            Err(e) => error!("[supervisor] proxy {} panicked: {}", name, panic_message(e)),
        }
        if started.elapsed() >= RESTART_STABLE_AFTER {
            backoff = RESTART_BACKOFF_MIN;
        }
        error!("[supervisor] restarting proxy {} in {}s", name, backoff.as_secs());
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {},
            _ = cancel.cancelled() => break,
        }
        backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
    }
    debug!("[supervisor] proxy {} stopped", name);
}

fn spawn_proxy(proxy: &Proxy, settings: &Arc<Settings>) -> ProxyTask {
    let key = ProxyKey::of(proxy);
    let bind = proxy.bind.clone();
    let remote = proxy.remote.clone();
    let s = settings.clone();
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    let name = key.to_string();

    let handle = if key.protocol == "UDP" {
        tokio::spawn(supervise(name, cancel.clone(), move || {
            let (b, r, s, c) = (bind.clone(), remote.clone(), s.clone(), c.clone());
            async move { udp::udp_proxy(&b, &r, s, c).await }
        }))
    } else {
        tokio::spawn(supervise(name, cancel.clone(), move || {
            let (b, r, s, c) = (bind.clone(), remote.clone(), s.clone(), c.clone());
            async move { tcp::tcp_proxy(&b, &r, s, c).await }
        }))
    };

    ProxyTask {
        handle,
        cancel,
        proxy: proxy.clone(),
    }
}

fn warn_duplicates(dups: &[Proxy]) {
    for d in dups {
        warn!("Duplicate proxy {} -> {} ignored (the first entry for this protocol and bind wins)",
            ProxyKey::of(d), d.remote);
    }
}

async fn reload_config(
    config_path: &Path,
    options: &Options,
    running: &mut BTreeMap<ProxyKey, ProxyTask>,
) {
    let config = match rproxy::load_config(config_path) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to reload configuration: {:?}", e);
            return;
        }
    };

    let settings = Arc::new(build_settings(options, config.settings));
    let (desired, dups) = desired_proxies(&config.proxies);
    warn_duplicates(&dups);
    let current: BTreeMap<ProxyKey, Proxy> =
        running.iter().map(|(k, t)| (k.clone(), t.proxy.clone())).collect();
    let plan = plan_reload(&current, &desired);

    // Stop removed and changed proxies, and wait (bounded) until they have released their
    // sockets, so a changed proxy can bind the same address again right away.
    let mut stopping = Vec::new();
    for key in &plan.stop {
        if let Some(task) = running.remove(key) {
            match desired.get(key) {
                Some(new) => info!("[reload] Restarting proxy {} ({}->{})", key, task.proxy.remote, new.remote),
                None => info!("[reload] Stopping proxy {}", key),
            }
            task.cancel.cancel();
            stopping.push(task.handle);
        }
    }
    for handle in stopping {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
    for key in &plan.keep {
        debug!("[reload] Proxy {} unchanged, keeping", key);
    }

    // Start new and changed proxies
    for proxy in &plan.start {
        let key = ProxyKey::of(proxy);
        info!("[reload] Starting proxy {} -> {}", key, proxy.remote);
        let task = spawn_proxy(proxy, &settings);
        running.insert(key, task);
    }

    info!("[reload] Configuration reloaded: {} proxies active", running.len());
}

/// Wait for a reload signal. On Unix uses SIGHUP, on Windows polls a signal file.
async fn wait_for_reload_signal() {
    #[cfg(unix)]
    {
        let mut sighup = tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::hangup()
        ).expect("Failed to register SIGHUP handler");
        sighup.recv().await;
    }

    #[cfg(not(unix))]
    {
        let signal_path = reload_signal_path()
            .unwrap_or_else(|_| std::env::temp_dir().join("rproxy.reload"));
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            if signal_path.exists() {
                let _ = std::fs::remove_file(&signal_path);
                break;
            }
        }
    }
}

#[tokio::main]
async fn main(){
    let options: Options = argh::from_env();

    // Handle -s reload
    if let Some(ref sig) = options.signal {
        match sig.as_str() {
            "reload" => {
                send_reload_signal();
                return;
            }
            _ => {
                eprintln!("Unknown signal: {}. Supported: reload", sig);
                std::process::exit(1);
            }
        }
    }

    // Setup logging
    if Path::new(&options.logger_settings).exists(){
        if let Err(e) = log4rs::init_file(&options.logger_settings, Default::default()) {
            eprintln!("Invalid logger settings {}: {:?}", options.logger_settings, e);
            std::process::exit(1);
        }
        debug!("NICE");
    } else {
        log::set_logger(&MY_LOGGER).unwrap();
        if options.debug {
            log::set_max_level(log::LevelFilter::Debug);
        } else {
            log::set_max_level(log::LevelFilter::Info);
        }
    }

    match options.config {
        None => {
            // Single proxy mode — no hot reload
            let settings = Arc::new(build_settings(&options, Settings::default()));
            let cancel = CancellationToken::new();
            let result = if options.protocol == "UDP"{
                udp::udp_proxy(&options.bind, &options.remote, settings, cancel).await
            } else if options.protocol == "TCP" {
                tcp::tcp_proxy(&options.bind, &options.remote, settings, cancel).await
            } else {
                Ok(())
            };
            if let Err(e) = result {
                error!("Proxy {} ({}) failed: {}", options.bind, options.protocol, e);
                std::process::exit(1);
            }
        },
        Some(ref config_path) => {
            if !config_path.as_path().exists() {
                error!("Invalid configuration file path {}", config_path.as_path().display());
                return;
            }

            // Write PID file for -s reload
            write_pid_file();

            let config = match rproxy::load_config(config_path.as_path()) {
                Ok(c) => c,
                Err(e) => {
                    error!("Failed to parse configuration: {:?}", e);
                    remove_pid_file();
                    return;
                }
            };

            let settings = Arc::new(build_settings(&options, config.settings));
            info!("Settings: max_connections={}, max_client_tunnels={}, keepalive_idle={}s, keepalive_interval={}s",
                settings.max_connections, settings.max_client_tunnels,
                settings.keepalive_idle, settings.keepalive_interval);

            // Spawn initial proxies, one per (protocol, bind)
            let (desired, dups) = desired_proxies(&config.proxies);
            warn_duplicates(&dups);
            let mut running: BTreeMap<ProxyKey, ProxyTask> = BTreeMap::new();
            for (key, proxy) in desired {
                let task = spawn_proxy(&proxy, &settings);
                running.insert(key, task);
            }

            info!("Started {} proxies, listening for reload signal", running.len());

            loop {
                tokio::select! {
                    _ = wait_for_reload_signal() => {
                        info!("[reload] Reload signal received, reloading configuration from {}", config_path.display());
                        reload_config(config_path.as_path(), &options, &mut running).await;
                    },
                    _ = tokio::signal::ctrl_c() => {
                        info!("Ctrl+C received, shutting down all proxies...");
                        for (key, task) in std::mem::take(&mut running) {
                            info!("Stopping proxy {}", key);
                            task.cancel.cancel();
                        }
                        break;
                    }
                }
            }

            remove_pid_file();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn px(protocol: &str, bind: &str, remote: &str) -> Proxy {
        Proxy { protocol: protocol.to_string(), bind: bind.to_string(), remote: remote.to_string() }
    }

    /// The shape of a relay config with a same-port TCP+UDP pair (as deployed on the relays).
    fn relay_config() -> Vec<Proxy> {
        vec![
            px("UDP", "0.0.0.0:11194", "10.0.0.7:11194"),
            px("TCP", "0.0.0.0:40000", "10.0.0.7:40000"),
            px("UDP", "0.0.0.0:40000", "10.0.0.7:40000"),
        ]
    }

    fn keys(v: &[ProxyKey]) -> Vec<String> {
        v.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn same_port_tcp_and_udp_are_distinct_proxies() {
        let (desired, dups) = desired_proxies(&relay_config());
        assert!(dups.is_empty());
        assert_eq!(desired.len(), 3, "a bind-only key would collapse 40000 to one entry");
    }

    #[test]
    fn duplicate_key_first_entry_wins() {
        let mut cfg = relay_config();
        cfg.push(px("TCP", "0.0.0.0:40000", "10.0.0.9:40000"));
        let (desired, dups) = desired_proxies(&cfg);
        assert_eq!(desired.len(), 3);
        assert_eq!(dups.len(), 1);
        let k = ProxyKey { protocol: "TCP", bind: "0.0.0.0:40000".to_string() };
        assert_eq!(desired[&k].remote, "10.0.0.7:40000");
    }

    #[test]
    fn effective_protocol_is_unchanged() {
        // Only exactly "UDP" selects the UDP relay; every other value is TCP (as before).
        assert_eq!(effective_protocol("UDP"), "UDP");
        assert_eq!(effective_protocol("TCP"), "TCP");
        assert_eq!(effective_protocol("udp"), "TCP");
        assert_eq!(effective_protocol(""), "TCP");
    }

    #[test]
    fn reload_adds_a_same_port_tcp_udp_pair() {
        let (running, _) = desired_proxies(&relay_config());
        let mut cfg = relay_config();
        cfg.push(px("TCP", "0.0.0.0:40010", "10.0.0.7:40010"));
        cfg.push(px("UDP", "0.0.0.0:40010", "10.0.0.7:40010"));
        let (desired, _) = desired_proxies(&cfg);
        let plan = plan_reload(&running, &desired);
        assert!(plan.stop.is_empty());
        assert_eq!(plan.keep.len(), 3);
        let started: Vec<String> = plan.start.iter().map(|p| ProxyKey::of(p).to_string()).collect();
        assert_eq!(started, vec!["TCP/0.0.0.0:40010", "UDP/0.0.0.0:40010"]);
    }

    #[test]
    fn reload_removes_a_same_port_tcp_udp_pair() {
        let mut cfg = relay_config();
        cfg.push(px("TCP", "0.0.0.0:40010", "10.0.0.7:40010"));
        cfg.push(px("UDP", "0.0.0.0:40010", "10.0.0.7:40010"));
        let (running, _) = desired_proxies(&cfg);
        let (desired, _) = desired_proxies(&relay_config());
        let plan = plan_reload(&running, &desired);
        assert_eq!(keys(&plan.stop), vec!["TCP/0.0.0.0:40010", "UDP/0.0.0.0:40010"]);
        assert!(plan.start.is_empty());
        assert_eq!(plan.keep.len(), 3);
    }

    #[test]
    fn reload_changes_only_the_protocol_whose_remote_changed() {
        let (running, _) = desired_proxies(&relay_config());
        let mut cfg = relay_config();
        cfg[2].remote = "10.0.0.8:40000".to_string(); // UDP 40000 only
        let (desired, _) = desired_proxies(&cfg);
        let plan = plan_reload(&running, &desired);
        assert_eq!(keys(&plan.stop), vec!["UDP/0.0.0.0:40000"]);
        assert_eq!(plan.start.len(), 1);
        assert_eq!(plan.start[0].remote, "10.0.0.8:40000");
        assert_eq!(keys(&plan.keep), vec!["TCP/0.0.0.0:40000", "UDP/0.0.0.0:11194"]);
    }

    #[test]
    fn reload_with_identical_config_changes_nothing() {
        let (running, _) = desired_proxies(&relay_config());
        let (desired, _) = desired_proxies(&relay_config());
        let plan = plan_reload(&running, &desired);
        assert!(plan.stop.is_empty() && plan.start.is_empty());
        assert_eq!(plan.keep.len(), 3);
    }

    #[tokio::test]
    async fn supervisor_restarts_a_panicked_proxy() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let (c2, k2) = (calls.clone(), cancel.clone());
        let sup = tokio::spawn(supervise("test".to_string(), cancel.clone(), move || {
            let n = c2.fetch_add(1, Ordering::SeqCst);
            let k = k2.clone();
            async move {
                if n == 0 {
                    panic!("injected failure");
                }
                k.cancelled().await;
                Ok(())
            }
        }));
        // first run panics; the restart follows after the 1 s minimum backoff
        for _ in 0..50 {
            if calls.load(Ordering::SeqCst) >= 2 { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the panicked proxy was not restarted");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), sup).await.expect("supervisor stops on cancel").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "no restart after a requested stop");
    }

    #[tokio::test]
    async fn supervisor_restarts_after_an_error_and_an_unexpected_return() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let (c2, k2) = (calls.clone(), cancel.clone());
        let sup = tokio::spawn(supervise("test".to_string(), cancel.clone(), move || {
            let n = c2.fetch_add(1, Ordering::SeqCst);
            let k = k2.clone();
            async move {
                match n {
                    0 => Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy")),
                    1 => Ok(()),
                    _ => { k.cancelled().await; Ok(()) }
                }
            }
        }));
        for _ in 0..60 {
            if calls.load(Ordering::SeqCst) >= 3 { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), sup).await.unwrap().unwrap();
    }

    async fn free_port() -> u16 {
        // a port free for both TCP and UDP on loopback
        loop {
            let t = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = t.local_addr().unwrap().port();
            if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
                return port;
            }
        }
    }

    async fn echo_servers() -> (u16, u16) {
        let tl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tport = tl.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = tl.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        let n = match s.read(&mut buf).await { Ok(0) | Err(_) => break, Ok(n) => n };
                        if s.write_all(&buf[..n]).await.is_err() { break; }
                    }
                });
            }
        });
        let us = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let uport = us.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, a) = us.recv_from(&mut buf).await.unwrap();
                let _ = us.send_to(&buf[..n], a).await;
            }
        });
        (tport, uport)
    }

    async fn tcp_roundtrip(port: u16) -> std::io::Result<tokio::net::TcpStream> {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        s.write_all(b"ping").await?;
        let mut buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(3), s.read_exact(&mut buf)).await??;
        assert_eq!(&buf, b"ping");
        Ok(s)
    }

    async fn udp_roundtrip(port: u16) -> bool {
        let u = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for _ in 0..10 {
            let _ = u.send_to(b"dgram", ("127.0.0.1", port)).await;
            let mut buf = [0u8; 16];
            if let Ok(Ok((n, _))) = tokio::time::timeout(Duration::from_millis(300), u.recv_from(&mut buf)).await {
                return &buf[..n] == b"dgram";
            }
        }
        false
    }

    fn write_config(path: &Path, proxies: &[Proxy]) {
        let cfg = rproxy::Config { settings: Settings::default(), proxies: proxies.to_vec() };
        rproxy::save_config(path, &cfg).unwrap();
    }

    /// End to end through the real reload path: a same-port TCP+UDP pair is added to a running
    /// set by reload (both relay), a live TCP session through a kept proxy survives the reload,
    /// and removing the pair by reload frees both sockets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reload_starts_and_stops_a_same_port_pair_keeping_live_sessions() {
        let (tport, uport) = echo_servers().await;
        let kept = free_port().await;
        let pair = free_port().await;
        let dir = std::env::temp_dir().join(format!("rproxy-test-{}-{}", std::process::id(), pair));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rproxy.json");
        let options: Options = Options::from_args(&["rproxy"], &[]).unwrap();

        let base = vec![px("TCP", &format!("127.0.0.1:{}", kept), &format!("127.0.0.1:{}", tport))];
        write_config(&path, &base);
        let mut running = BTreeMap::new();
        reload_config(&path, &options, &mut running).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut live = tcp_roundtrip(kept).await.expect("kept proxy relays");

        let mut with_pair = base.clone();
        with_pair.push(px("TCP", &format!("127.0.0.1:{}", pair), &format!("127.0.0.1:{}", tport)));
        with_pair.push(px("UDP", &format!("127.0.0.1:{}", pair), &format!("127.0.0.1:{}", uport)));
        write_config(&path, &with_pair);
        reload_config(&path, &options, &mut running).await;
        assert_eq!(running.len(), 3);
        tokio::time::sleep(Duration::from_millis(300)).await;
        tcp_roundtrip(pair).await.expect("TCP half of the pair relays");
        assert!(udp_roundtrip(pair).await, "UDP half of the pair relays");

        // the session opened before the reload is still the same, working connection
        live.write_all(b"pong").await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(3), live.read_exact(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf, b"pong");

        write_config(&path, &base);
        reload_config(&path, &options, &mut running).await;
        assert_eq!(running.len(), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(std::net::TcpListener::bind(("127.0.0.1", pair)).is_ok(), "TCP socket released");
        assert!(std::net::UdpSocket::bind(("127.0.0.1", pair)).is_ok(), "UDP socket released");

        for (_, t) in std::mem::take(&mut running) { t.cancel.cancel(); }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
