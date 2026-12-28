mod alsa_connect;
mod config;
mod lua_api;
mod lua_stdlib_tests;
mod obs;
mod osc;
mod osc_params;
mod route;
mod timer;

use clap::Parser;
use anyhow::{Context as _, Result};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use alsa_connect::ConnectionManager;
use config::Config;
use obs::ObsManager;
use route::Route;

// ── OSC dispatch ──────────────────────────────────────────────────────────────

/// A map from route name to an OSC injector closure.
///
/// `Route` is `!Send` (ALSA raw pointers), so we can't share the routes map
/// with the receiver thread. Instead, each route hands out a lightweight
/// `Send + 'static` closure that forwards events into its event channel.
type OscDispatch =
    Arc<Mutex<HashMap<String, Box<dyn Fn(std::net::SocketAddr, String, Vec<rosc::OscType>) + Send>>>>;

/// Bind a UDP port and dispatch incoming packets to routes by address prefix
/// (`/route-name/rest` → the route named `route-name`).
fn start_osc_receiver(port: u16, dispatch: OscDispatch) -> Option<osc::OscReceiver> {
    match osc::OscReceiver::spawn(port, move |from, address, args| {
        debug!("OSC received: address='{}' from={}", address, from);
        let route_name = address
            .strip_prefix('/')
            .and_then(|s| s.split('/').next())
            .unwrap_or("");
        if route_name.is_empty() {
            warn!("OSC: ignoring message with empty route prefix: '{}'", address);
            return;
        }
        let guard = dispatch.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(inject) = guard.get(route_name) {
            inject(from, address, args);
        } else {
            // debug, not warn: any external OSC peer we talk to (e.g. a
            // Non-Mixer-XT controller's own scan-on-hello /signal/list) can
            // legitimately send unsolicited traffic that doesn't belong to
            // any loaded route. That's expected, not a misconfiguration.
            debug!("OSC: no route for address '{}' (prefix '{}')", address, route_name);
        }
    }) {
        Ok(rx) => {
            info!("OSC receiver on UDP port {}", port);
            Some(rx)
        }
        Err(e) => {
            warn!("Failed to start OSC receiver on port {}: {}", port, e);
            None
        }
    }
}

// ── Daemon state ──────────────────────────────────────────────────────────────

/// All mutable daemon state: config, loaded routes, ALSA connection manager,
/// and the OSC receive side (dispatch table + one UDP socket per needed port).
/// Owned entirely by the main event loop, so plain fields (no `Rc<RefCell<_>>`)
/// suffice — nothing else holds a reference to this state.
struct Daemon {
    routes_dir: PathBuf,
    config: Arc<Config>,
    routes: HashMap<String, Route>,
    conn_mgr: Arc<ConnectionManager>,
    osc_dispatch: OscDispatch,
    osc_receivers: HashMap<u16, osc::OscReceiver>,
    obs_manager: Arc<ObsManager>,
}

impl Daemon {
    fn new(
        routes_dir: PathBuf,
        config: Arc<Config>,
        conn_mgr: Arc<ConnectionManager>,
        obs_manager: Arc<ObsManager>,
    ) -> Self {
        Daemon {
            routes_dir,
            config,
            routes: HashMap::new(),
            conn_mgr,
            osc_dispatch: Arc::new(Mutex::new(HashMap::new())),
            osc_receivers: HashMap::new(),
            obs_manager,
        }
    }

    fn register_route_osc(&self, name: &str, route: &Route) {
        self.osc_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_string(), Box::new(route.make_osc_injector()));
    }

    fn unregister_route_osc(&self, name: &str) {
        self.osc_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
    }

    fn register_route_obs(&self, name: &str, route: &Route) {
        let injector: obs::EventInjector = Arc::new(route.make_obs_injector());
        self.obs_manager.register_route(name, &route.obs_connections, &injector);
    }

    fn unregister_route_obs(&self, name: &str) {
        self.obs_manager.unregister_route(name);
    }

    /// Collect the set of UDP ports that need a running receiver: the global
    /// config port (if set) plus every per-route declared receive port.
    fn needed_osc_ports(&self) -> HashSet<u16> {
        let mut ports = HashSet::new();
        if let Some(p) = self.config.osc_receive_port {
            ports.insert(p);
        }
        for route in self.routes.values() {
            if let Some(p) = route.osc_receive_port {
                ports.insert(p);
            }
        }
        ports
    }

    /// Ensure exactly one receiver is running for each needed port.
    fn sync_osc_receivers(&mut self) {
        let needed = self.needed_osc_ports();
        for &port in &needed {
            if let std::collections::hash_map::Entry::Vacant(e) = self.osc_receivers.entry(port)
                && let Some(rx) = start_osc_receiver(port, Arc::clone(&self.osc_dispatch)) {
                e.insert(rx);
            }
        }
        self.osc_receivers.retain(|p, _| needed.contains(p));
    }

    fn load_all_routes(&mut self) -> Result<()> {
        let entries = match std::fs::read_dir(&self.routes_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&self.routes_dir)
                    .with_context(|| format!("create routes directory {}", self.routes_dir.display()))?;
                info!("Created routes directory: {}", self.routes_dir.display());
                return Ok(());
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("open routes directory {}", self.routes_dir.display()));
            }
        };

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "lua") {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_string();

                match Route::start(&path, &self.config, None, &self.obs_manager) {
                    Ok(route) => {
                        self.conn_mgr.register_route(&name, route.port_decl(), &route.connect_decl);
                        self.register_route_osc(&name, &route);
                        self.register_route_obs(&name, &route);
                        info!("Loaded route: {}", name);
                        self.routes.insert(name, route);
                    }
                    Err(e) => error!("Failed to load route {}: {}", name, e),
                }
            }
        }
        self.conn_mgr.apply_all();
        Ok(())
    }

    fn reload_all_routes(&mut self) {
        let names: Vec<String> = self.routes.keys().cloned().collect();
        for name in names {
            let path = self.routes_dir.join(format!("{name}.lua"));
            match Route::start(&path, &self.config, self.routes.get_mut(&name), &self.obs_manager) {
                Ok(route) => {
                    self.conn_mgr.register_route(&name, route.port_decl(), &route.connect_decl);
                    self.register_route_osc(&name, &route);
                    self.register_route_obs(&name, &route);
                    self.routes.insert(name.clone(), route);
                    info!("Reloaded route '{}' with new config", name);
                }
                Err(e) => error!("Failed to reload route '{}': {}", name, e),
            }
        }
        self.conn_mgr.apply_all();
    }

    fn handle_route_changed(&mut self, path: &Path) {
        let name = match path.file_stem().and_then(|s| s.to_str()) {
            Some(n) => n.to_string(),
            None => return,
        };

        if path.exists() {
            info!("Detected change in {}.lua — reloading", name);
            match Route::start(path, &self.config, self.routes.get_mut(&name), &self.obs_manager) {
                Ok(route) => {
                    self.conn_mgr.register_route(&name, route.port_decl(), &route.connect_decl);
                    self.conn_mgr.apply_all();
                    self.register_route_osc(&name, &route);
                    self.register_route_obs(&name, &route);
                    self.routes.insert(name.clone(), route);
                    self.sync_osc_receivers();
                    info!("Reloaded route: {}", name);
                }
                Err(e) => error!("Failed to reload route {}: {}", name, e),
            }
        } else {
            // Wait for its state to be saved: some editors replace a file by
            // removing it first, so the route may be about to start again.
            if let Some(thread) = self.routes.remove(&name).and_then(|mut r| r.shutdown())
                && !route::wait_until_stopped(&thread, Instant::now() + route::STOP_TIMEOUT) {
                error!("Route '{}' did not stop within {:?}", name, route::STOP_TIMEOUT);
            }
            self.conn_mgr.unregister_route(&name);
            self.unregister_route_osc(&name);
            self.unregister_route_obs(&name);
            self.sync_osc_receivers();
            info!("Removed route: {}", name);
        }
    }

    fn handle_config_changed(&mut self) {
        info!("config.toml changed — reloading");
        match self.config.reload() {
            Ok(new_cfg) => {
                if new_cfg.routes_dir != self.routes_dir {
                    warn!(
                        "routes_dir changed in config.toml — restart the daemon for this to take effect"
                    );
                }
                self.obs_manager.sync(&new_cfg.obs);
                self.config = Arc::new(new_cfg);
                self.reload_all_routes();
                self.sync_osc_receivers();
                info!("Config reloaded");
            }
            Err(e) => error!("Failed to reload config.toml: {}", e),
        }
    }

    fn send_resync_all(&self) {
        for (name, route) in &self.routes {
            route.send_resync();
            debug!("Queued resync for route '{}'", name);
        }
    }

    fn status_text(&self) -> String {
        let mut route_names: Vec<&String> = self.routes.keys().collect();
        route_names.sort();
        let mut ports: Vec<u16> = self.osc_receivers.keys().copied().collect();
        ports.sort_unstable();
        format!(
            "pid: {}\nroutes: {}\nosc_recv: {}\nconfig: {}\ncache: {}\nsocket: {}\n",
            std::process::id(),
            if route_names.is_empty() {
                "(none)".into()
            } else {
                route_names.into_iter().cloned().collect::<Vec<_>>().join(", ")
            },
            if ports.is_empty() { "(none)".into() } else { ports.iter().map(std::string::ToString::to_string).collect::<Vec<_>>().join(", ") },
            self.config.config_path.as_deref().map_or_else(|| "(defaults)".into(), |p| p.display().to_string()),
            self.config.cache_dir().display(),
            config::control_socket_path().display(),
        )
    }

    /// Send a `Shutdown` command to every route and wait for their event-loop
    /// threads to finish (which includes saving persisted state).
    ///
    /// Gives up on routes still running after `timeout`, so that one stuck
    /// script can't hold the whole daemon until systemd sends SIGKILL.
    fn graceful_shutdown(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let handles: Vec<(String, std::thread::JoinHandle<()>)> = std::mem::take(&mut self.routes)
            .into_iter()
            .filter_map(|(name, mut route)| route.shutdown().map(|h| (name, h)))
            .collect();
        let mut all_stopped = true;
        for (name, h) in handles {
            if !route::wait_until_stopped(&h, deadline) {
                error!(
                    "Route '{}' did not stop within {:?} — exiting without it; its state may not be saved",
                    name, timeout
                );
                all_stopped = false;
                continue;
            }
            if let Err(e) = h.join() {
                let msg = e.downcast_ref::<&str>().copied()
                    .or_else(|| e.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("(unknown panic payload)");
                warn!("Route '{}' thread panicked: {}", name, msg);
            }
        }
        if all_stopped {
            info!("All routes shut down");
        }
    }
}

// ── Control socket ────────────────────────────────────────────────────────────

enum ControlCmd {
    Resync { reply: oneshot::Sender<String> },
    Reload { reply: oneshot::Sender<String> },
    Status { reply: oneshot::Sender<String> },
}

/// RAII guard: removes the socket file on drop.
struct ControlSocketFile(PathBuf);

impl Drop for ControlSocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Bind the control socket, set permissions (0o660), and spawn the accept loop.
fn start_control_socket(
    path: &Path,
    tx: mpsc::Sender<ControlCmd>,
) -> Result<ControlSocketFile> {
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create socket dir {}", parent.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("bind control socket {}", path.display()))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660));
    info!("Control socket: {}", path.display());

    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let tx = tx.clone();
                    tokio::spawn(async move { handle_control_conn(stream, tx).await });
                }
                Err(e) => { error!("Control socket accept: {}", e); break; }
            }
        }
    });

    Ok(ControlSocketFile(path.to_path_buf()))
}

/// Handle one control connection: read a command, send to the main loop, write the reply.
async fn handle_control_conn(stream: tokio::net::UnixStream, tx: mpsc::Sender<ControlCmd>) {
    let (read_half, mut write_half) = stream.into_split();
    let Ok(Some(line)) = tokio::io::BufReader::new(read_half).lines().next_line().await else {
        return;
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    let cmd = match line.trim() {
        "resync" => ControlCmd::Resync { reply: reply_tx },
        "reload" => ControlCmd::Reload { reply: reply_tx },
        "status" => ControlCmd::Status { reply: reply_tx },
        other => {
            let _ = write_half.write_all(format!("error: unknown command '{other}'\n").as_bytes()).await;
            return;
        }
    };
    if tx.send(cmd).await.is_ok()
        && let Ok(response) = reply_rx.await {
        let _ = write_half.write_all(response.as_bytes()).await;
    }
}

/// Client-side: connect to the control socket, send a command, print the reply.
async fn do_control_cmd(cmd: &str) -> Result<()> {
    let path = config::control_socket_path();
    let stream = tokio::net::UnixStream::connect(&path).await
        .with_context(|| format!("connect to {}: is midi-daemon running?", path.display()))?;
    let (read_half, mut write_half) = stream.into_split();
    write_half.write_all(format!("{cmd}\n").as_bytes()).await?;
    let mut lines = tokio::io::BufReader::new(read_half).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        println!("{line}");
    }
    Ok(())
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[derive(clap::Subcommand)]
enum Cmd {
    /// Re-apply all current param values to connected OSC clients
    Resync,
    /// Hot-reload all route scripts in the running daemon
    Reload,
    /// Print status of the running daemon
    Status,
}

#[derive(Parser)]
#[command(version)]
#[command(about = "A Lua-scriptable MIDI routing daemon")]
struct Cli {
    /// Log level (e.g. debug, info, warn, error)
    #[arg(long)] log_level: Option<String>,
    /// Path to config file (overrides $`MIDI_DAEMON_CONFIG` and default search)
    #[arg(long)] config: Option<PathBuf>,
    /// Path to routes directory (overrides `routes_dir` in config file)
    #[arg(long)] routes: Option<PathBuf>,
    /// Control command to send to a running daemon (omit to start the daemon)
    #[command(subcommand)] command: Option<Cmd>,
}

// Top-level daemon wiring (config, control socket, routes, watchers, signal
// handlers, main select loop) — inherently a flat sequence of one-time setup.
#[allow(clippy::too_many_lines)]
#[tokio::main]
async fn main() -> Result<()> {
    enum WatchEvent {
        RouteChanged(PathBuf),
        ConfigChanged,
    }
    use tokio::signal::unix::{signal, SignalKind};

    let cli = Cli::parse();

    match cli.command {
        Some(Cmd::Resync) => return do_control_cmd("resync").await,
        Some(Cmd::Reload) => return do_control_cmd("reload").await,
        Some(Cmd::Status) => return do_control_cmd("status").await,
        None => {}
    }

    let log_filter = if let Some(level) = cli.log_level {
        format!("midi_daemon={level}")
    } else {
        std::env::var("RUST_LOG").unwrap_or_else(|_| "midi_daemon=info".to_string())
    };

    tracing_subscriber::fmt()
        .with_env_filter(log_filter)
        .init();

    let config = Config::find_and_load_with_overrides(
        cli.config.as_deref(),
        cli.routes.as_deref(),
    )?;

    // Signal handlers. Installed before any route starts, so a stop during
    // startup is held for the main loop instead of killing the process.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigusr1 = signal(SignalKind::user_defined1())?;

    info!("Starting midi-daemon");
    info!("Routes directory: {}", config.routes_dir.display());

    let routes_dir = config.routes_dir.clone();
    let config = Arc::new(config);

    // Bind control socket (removed automatically on drop).
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlCmd>(8);
    let _ctrl_socket = start_control_socket(&config::control_socket_path(), ctrl_tx)?;

    let conn_mgr = Arc::new(ConnectionManager::new());
    Arc::clone(&conn_mgr).spawn_watcher();

    let obs_manager = ObsManager::new(&config.obs);

    let mut daemon = Daemon::new(routes_dir.clone(), config, conn_mgr, obs_manager);
    daemon.load_all_routes()?;
    daemon.sync_osc_receivers();

    // inotify watcher for hot-reload
    let (tx, mut rx) = mpsc::channel::<WatchEvent>(32);

    let config_path = daemon.config.config_path.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                    for path in event.paths {
                        if path.extension().is_some_and(|e| e == "lua") {
                            let _ = tx.blocking_send(WatchEvent::RouteChanged(path));
                        } else if config_path.as_deref() == Some(path.as_path()) {
                            let _ = tx.blocking_send(WatchEvent::ConfigChanged);
                        }
                    }
                }
                _ => {}
            }
        }
    })?;

    watcher.watch(&routes_dir, RecursiveMode::NonRecursive)?;
    info!("Watching {} for changes", routes_dir.display());

    if let Some(ref cfg_path) = daemon.config.config_path {
        let cfg_dir = cfg_path.parent().unwrap_or(cfg_path.as_path());
        if cfg_dir != routes_dir.as_path() {
            watcher.watch(cfg_dir, RecursiveMode::NonRecursive)?;
            info!("Watching {} for changes", cfg_dir.display());
        }
    }

    // Main event loop
    loop {
        tokio::select! {
            biased;
            _ = sigterm.recv() => {
                info!("Received SIGTERM — shutting down");
                break;
            }
            _ = sigint.recv() => {
                info!("Received SIGINT — shutting down");
                break;
            }
            _ = sigusr1.recv() => {
                info!("Received SIGUSR1 — resyncing all route params");
                daemon.send_resync_all();
            }
            Some(cmd) = ctrl_rx.recv() => {
                match cmd {
                    ControlCmd::Resync { reply } => {
                        info!("Control: resync");
                        daemon.send_resync_all();
                        let _ = reply.send("ok\n".to_string());
                    }
                    ControlCmd::Reload { reply } => {
                        info!("Control: reload");
                        daemon.handle_config_changed();
                        let _ = reply.send("ok\n".to_string());
                    }
                    ControlCmd::Status { reply } => {
                        let _ = reply.send(daemon.status_text());
                    }
                }
            }
            event = rx.recv() => {
                match event {
                    Some(WatchEvent::RouteChanged(path)) => {
                        daemon.handle_route_changed(&path);
                    }
                    Some(WatchEvent::ConfigChanged) => {
                        daemon.handle_config_changed();
                    }
                    None => {
                        info!("Watch channel closed — shutting down");
                        break;
                    }
                }
            }
        }
    }

    daemon.graceful_shutdown(route::STOP_TIMEOUT);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a route script and let the daemon pick it up, as the file watcher does.
    fn add_route(daemon: &mut Daemon, name: &str, script: &str) {
        let path = daemon.routes_dir.join(format!("{name}.lua"));
        std::fs::write(&path, script).unwrap();
        daemon.handle_route_changed(&path);
    }

    fn test_daemon(dir: &Path) -> Daemon {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir.join("routes")).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, format!("state_dir = {:?}\n", dir.join("state"))).unwrap();
        let config =
            Config::find_and_load_with_overrides(Some(&config_path), Some(&dir.join("routes"))).unwrap();
        let obs_manager = ObsManager::new(&config.obs);
        Daemon::new(dir.join("routes"), Arc::new(config), Arc::new(ConnectionManager::new()), obs_manager)
    }

    fn saved_count(dir: &Path, route: &str) -> Option<i64> {
        let text = std::fs::read_to_string(dir.join("state").join(route).join("state.json")).ok()?;
        serde_json::from_str::<serde_json::Value>(&text).ok()?["n"].as_i64()
    }

    const COUNT_OSC: &str = "
        n = 0
        function on_osc(msg)
            if n == 0 then local t = os.clock(); while os.clock() - t < 0.3 do end end
            n = n + 1
        end
        function on_shutdown() save_state({ n = n }) end";

    // In a tokio runtime, as in main(): blocking channel sends panic there.
    #[tokio::test]
    async fn shutdown_saves_state_when_event_queue_is_full() {
        let dir = std::env::temp_dir().join("midi_daemon_test_shutdown_full_queue");
        let mut daemon = test_daemon(&dir);
        add_route(&mut daemon, "busy", COUNT_OSC);

        // The first event keeps the handler busy while the rest fill the queue.
        let inject = daemon.routes["busy"].make_osc_injector();
        for _ in 0..400 {
            inject("127.0.0.1:9".parse().unwrap(), "/busy/x".into(), vec![]);
        }
        daemon.graceful_shutdown(Duration::from_secs(5));

        // Queue capacity is 256; a few slots may have held timer ticks.
        let n = saved_count(&dir, "busy").expect("on_shutdown() did not save state");
        assert!(n > 200, "queued events were not handled before saving: n = {n}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shutdown_gives_up_on_stuck_route_and_saves_the_others() {
        let dir = std::env::temp_dir().join("midi_daemon_test_shutdown_stuck");
        let mut daemon = test_daemon(&dir);
        // Bounded, so the leftover thread ends even if the test process lives on.
        add_route(&mut daemon, "stuck", "
            function on_startup() local t = os.clock(); while os.clock() - t < 5 do end end");
        add_route(&mut daemon, "good", COUNT_OSC);

        let started = Instant::now();
        daemon.graceful_shutdown(Duration::from_millis(500));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(saved_count(&dir, "good"), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each copy adds 1 to the count it loaded, and appends to `log` when it stops.
    fn generation_script(log: &Path) -> String {
        format!(
            "function on_startup() n = (load_state().n or 0) + 1 end
             function on_shutdown()
                 save_state({{ n = n }})
                 local f = io.open({log:?}, 'a'); f:write(n, ' '); f:close()
             end"
        )
    }

    #[tokio::test]
    async fn reload_stops_old_copy_and_hands_over_its_state() {
        let dir = std::env::temp_dir().join("midi_daemon_test_reload_handover");
        let mut daemon = test_daemon(&dir);
        let log = dir.join("log");
        let script = generation_script(&log);

        add_route(&mut daemon, "r", &script);
        add_route(&mut daemon, "r", &script); // edited
        daemon.reload_all_routes(); // config changed
        add_route(&mut daemon, "r", "function on_startup( -- syntax error"); // keeps running
        std::fs::remove_file(daemon.routes_dir.join("r.lua")).unwrap();
        daemon.handle_route_changed(&daemon.routes_dir.join("r.lua")); // removed
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "1 2 3 ");
        add_route(&mut daemon, "r", &script); // and put back
        daemon.graceful_shutdown(Duration::from_secs(5));

        assert_eq!(std::fs::read_to_string(&log).unwrap(), "1 2 3 4 ");
        assert_eq!(saved_count(&dir, "r"), Some(4));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
