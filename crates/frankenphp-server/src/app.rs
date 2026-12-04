//! Turns a [`Config`] into a running server: PHP runtime, sites, listeners,
//! the Mercure hub and the admin endpoint; reloads it and stops it gracefully.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::Error;
use crate::acme::{AcmeManager, AcmeSettings};
use crate::admin::Admin;
use crate::config::{
    AutoHttps, Config, DEFAULT_GRACE_PERIOD, DEFAULT_HTTP_PORT, DEFAULT_REQUEST_BODY_TIMEOUT,
    FileServerOptions, FileServerValue, MaxThreadsValue, MercureConfig, SiteConfig, WorkerToml,
    parse_listen_address,
};
use crate::file_server::FileServer;
use crate::http_server::{
    self, Handler, Listener, ListenerSpec, MercureMount, Redirect, Site, TlsMode,
};
use crate::matcher::PathMatcher;
use crate::php_server::{PhpServer, PhpServerOptions};
use crate::routes::NativeRoutes;

/// A running server. Dropping it does not stop PHP: call [`App::shutdown`].
pub struct App {
    ctl: Arc<Controller>,
}

/// Owns the running configuration and applies new ones.
pub(crate) struct Controller {
    /// `None` once stopped. The lock serializes reloads.
    state: tokio::sync::Mutex<Option<State>>,
    snapshot: RwLock<Snapshot>,
    config_path: Option<PathBuf>,
    /// Configuration files hidden from the file servers.
    hidden: Vec<String>,
    /// Rust handlers answering before PHP on every site.
    routes: NativeRoutes,
    /// Parent of the listener tokens: cancelled by the final shutdown.
    shutdown: CancellationToken,
    weak: Weak<Controller>,
}

/// What the synchronous accessors and the admin endpoint read.
#[derive(Default)]
struct Snapshot {
    site_addrs: Vec<Vec<SocketAddr>>,
    admin_addr: Option<SocketAddr>,
    metrics: Option<Arc<frankenphp::PrometheusMetrics>>,
    shutdown_delay: Duration,
}

struct State {
    config: Config,
    /// Kept to restart the previous runtime when a reload fails in `init`.
    php_config: frankenphp::Config,
    listeners: Vec<Running>,
    admin: Option<Running>,
    /// Stopped listeners still draining their connections.
    retired: Vec<JoinHandle<()>>,
    hub: Option<(MercureConfig, MercureMount)>,
    acme: Vec<Arc<AcmeManager>>,
    metrics: Option<Arc<frankenphp::PrometheusMetrics>>,
}

struct Running {
    addr: SocketAddr,
    local: SocketAddr,
    listener: Arc<Listener>,
    token: CancellationToken,
    handle: JoinHandle<()>,
}

impl Running {
    fn retire(self, retired: &mut Vec<JoinHandle<()>>) {
        tracing::info!(address = %self.local, "stopped listening");
        self.token.cancel();
        retired.push(self.handle);
    }
}

/// Where a planned listener's socket comes from.
enum Socket {
    /// The running listener at this index keeps serving with the new specification.
    Reuse(usize),
    New(TcpListener, SocketAddr),
}

struct PlannedListener {
    addr: SocketAddr,
    sites: Vec<usize>,
    spec: ListenerSpec,
    socket: Socket,
}

enum PlannedAdmin {
    Disabled,
    Keep,
    New(TcpListener, SocketAddr),
}

/// A validated configuration, its sockets bound, ready to replace the running one.
struct Plan {
    config: Config,
    php_config: frankenphp::Config,
    listeners: Vec<PlannedListener>,
    admin: PlannedAdmin,
    hub: Option<(MercureConfig, MercureMount)>,
    acme: Vec<Arc<AcmeManager>>,
    metrics: Option<Arc<frankenphp::PrometheusMetrics>>,
}

/// TLS of a listener group, compared to share listeners and certificate managers.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TlsSpec {
    Files(PathBuf, PathBuf),
    Acme(AcmeSettings),
}

struct ListenerGroup {
    key: String,
    addr: SocketAddr,
    sites: Vec<(usize, Arc<Site>)>,
    tls: Option<TlsSpec>,
    http2: bool,
    h2c: bool,
}

impl App {
    /// Starts PHP and the listeners. `config_path` is hidden from the file
    /// servers and re-read on SIGHUP.
    pub async fn start(config: Config, config_path: Option<&Path>) -> Result<Self, Error> {
        Self::start_with_routes(config, config_path, NativeRoutes::default()).await
    }

    /// Like [`App::start`], with Rust handlers that answer their paths
    /// before PHP on every site. They are kept across reloads.
    pub async fn start_with_routes(
        config: Config,
        config_path: Option<&Path>,
        routes: NativeRoutes,
    ) -> Result<Self, Error> {
        let ctl = Arc::new_cyclic(|weak| Controller {
            state: tokio::sync::Mutex::new(None),
            snapshot: RwLock::new(Snapshot::default()),
            config_path: config_path.map(Path::to_path_buf),
            hidden: hidden_config_files(config_path),
            routes,
            shutdown: CancellationToken::new(),
            weak: weak.clone(),
        });

        let mut state = ctl.state.lock().await;
        let plan = ctl.prepare(config, None).await?;
        let php_config = plan.php_config.clone();
        tokio::task::spawn_blocking(move || frankenphp::init(php_config))
            .await
            .map_err(|e| Error::Io(format!("PHP startup panicked: {e}")))??;
        *state = Some(ctl.commit(plan, None));
        drop(state);

        Ok(Self { ctl })
    }

    /// Addresses the site at `index` (in configuration order) listens on.
    pub fn site_addrs(&self, index: usize) -> Vec<SocketAddr> {
        self.ctl
            .snapshot()
            .site_addrs
            .get(index)
            .cloned()
            .unwrap_or_default()
    }

    pub fn admin_addr(&self) -> Option<SocketAddr> {
        self.ctl.snapshot().admin_addr
    }

    /// Replaces the running configuration, like Caddy's `/load`. The new
    /// configuration is validated and its listeners bound before anything
    /// running changes; on error the previous configuration keeps serving.
    pub async fn reload(&self, config: Config) -> Result<(), Error> {
        self.ctl.reload(config).await
    }

    /// Re-reads the configuration file given to [`App::start`].
    pub async fn reload_config_file(&self) -> Result<(), Error> {
        self.ctl.reload_config_file().await
    }

    /// Waits for `shutdown_delay`, stops accepting connections, lets
    /// in-flight requests finish within the grace period, then stops PHP.
    pub async fn shutdown(self) {
        self.ctl.shutdown().await;
    }

    /// Serves until SIGINT or SIGTERM, then shuts down gracefully. SIGHUP
    /// reloads the configuration file.
    pub async fn run_until_signal(self) {
        wait_for_signal(&self).await;
        tracing::info!("shutting down");
        self.shutdown().await;
    }
}

impl Controller {
    fn snapshot(&self) -> std::sync::RwLockReadGuard<'_, Snapshot> {
        self.snapshot.read().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn metrics(&self) -> Option<Arc<frankenphp::PrometheusMetrics>> {
        self.snapshot().metrics.clone()
    }

    pub(crate) async fn reload_config_file(&self) -> Result<(), Error> {
        let Some(path) = &self.config_path else {
            return Err(Error::Config(
                "the server was not started from a configuration file".into(),
            ));
        };
        let config = Config::from_file(path)?;
        self.reload(config).await
    }

    pub(crate) async fn reload(&self, config: Config) -> Result<(), Error> {
        let Some(ctl) = self.weak.upgrade() else {
            return Err(Error::Io("the server is stopped".into()));
        };
        // A separate task completes the reload even if the caller is dropped,
        // e.g. when the client of `/load` disconnects.
        tokio::spawn(async move { ctl.apply(config).await })
            .await
            .map_err(|e| Error::Io(format!("reload task failed: {e}")))?
    }

    async fn apply(&self, config: Config) -> Result<(), Error> {
        let mut guard = self.state.lock().await;
        let Some(current) = guard.take() else {
            return Err(Error::Io("the server is stopped".into()));
        };

        let plan = match self.prepare(config, Some(&current)).await {
            Ok(plan) => plan,
            Err(e) => {
                *guard = Some(current);
                return Err(e);
            }
        };

        let new_php = plan.php_config.clone();
        let old_php = current.php_config.clone();
        let swapped = tokio::task::spawn_blocking(move || {
            frankenphp::shutdown();
            match frankenphp::init(new_php) {
                Ok(()) => Ok(()),
                Err(e) => Err((e, frankenphp::init(old_php).err())),
            }
        })
        .await
        .map_err(|e| Error::Io(format!("PHP reload panicked: {e}")))?;

        match swapped {
            Ok(()) => {
                *guard = Some(self.commit(plan, Some(current)));
                tracing::info!("configuration reloaded");
                Ok(())
            }
            Err((e, restore_error)) => {
                // The plan's new sockets and certificate managers are dropped here.
                *guard = Some(current);
                match restore_error {
                    None => Err(Error::Php(e)),
                    Some(restore) => {
                        tracing::error!(error = %restore, "cannot restart the previous PHP runtime");
                        Err(Error::Io(format!(
                            "{e}; restarting the previous PHP runtime also failed: {restore}"
                        )))
                    }
                }
            }
        }
    }

    /// Validates `config`, builds its sites and binds the addresses the
    /// running configuration doesn't already listen on.
    async fn prepare(&self, config: Config, current: Option<&State>) -> Result<Plan, Error> {
        config.validate()?;

        let metrics = config.metrics.then(|| {
            current
                .and_then(|c| c.metrics.clone())
                .unwrap_or_else(|| Arc::new(frankenphp::PrometheusMetrics::new(None)))
        });

        let hub = match &config.mercure {
            None => None,
            Some(mercure) => {
                let reused = current
                    .and_then(|c| c.hub.as_ref())
                    .filter(|(running, _)| running == mercure)
                    .map(|(_, mount)| mount.clone());
                let mount = match reused {
                    Some(mount) => mount,
                    None => MercureMount {
                        hub: frankenphp_mercure::Hub::new(mercure.to_hub_config()?)
                            .map_err(|e| Error::Config(format!("mercure: {e}")))?,
                        closed: CancellationToken::new(),
                    },
                };
                Some((mercure.clone(), mount))
            }
        };

        let (mut php_config, sites) = build(
            &config,
            &self.hidden,
            &self.routes,
            hub.as_ref().map(|h| &h.1),
        )?;
        if let Some(metrics) = &metrics {
            php_config.metrics = Some(metrics.clone() as Arc<dyn frankenphp::Metrics>);
        }
        frankenphp::validate(&php_config)?;

        let grace = config.grace_period.map_or(DEFAULT_GRACE_PERIOD, |d| d.0);
        let groups = group_listeners(&config, sites)?;
        let mut acme: Vec<Arc<AcmeManager>> = Vec::new();
        let mut specs = Vec::new();
        for group in groups {
            let tls = match &group.tls {
                None => None,
                Some(TlsSpec::Files(cert, key)) => Some(TlsMode::Static(
                    http_server::load_tls_config(cert, key, group.http2)?,
                )),
                Some(TlsSpec::Acme(settings)) => {
                    let manager = match acme.iter().find(|m| &m.settings == settings) {
                        Some(m) => m.clone(),
                        None => {
                            let reused = current.and_then(|c| {
                                c.acme.iter().find(|m| &m.settings == settings).cloned()
                            });
                            let m = match reused {
                                Some(m) => m,
                                None => AcmeManager::start(settings.clone())?,
                            };
                            acme.push(m.clone());
                            m
                        }
                    };
                    Some(TlsMode::Acme {
                        default: manager.server_config(group.http2)?,
                        challenge: manager.challenge_config(),
                    })
                }
            };
            let http2 = if tls.is_some() {
                group.http2
            } else {
                group.h2c
            };
            specs.push((
                group.key,
                group.addr,
                group.sites.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
                ListenerSpec {
                    tls,
                    http2,
                    handler: Handler::Sites(group.sites.into_iter().map(|(_, s)| s).collect()),
                    grace,
                },
            ));
        }
        let mut listeners = Vec::new();
        let mut site_ports: Vec<Option<u16>> = vec![None; config.sites.len()];
        for (key, addr, sites, spec) in specs {
            let socket = bind_or_reuse(current, &key, addr).await?;
            let local = match &socket {
                Socket::Reuse(index) => current.expect("reused").listeners[*index].local,
                Socket::New(_, local) => *local,
            };
            for &index in &sites {
                site_ports[index].get_or_insert(local.port());
            }
            listeners.push(PlannedListener {
                addr,
                sites,
                spec,
                socket,
            });
        }
        if let Some((addr, redirect)) = redirect_listener(&config, &listeners, &site_ports)? {
            let key = addr.to_string();
            listeners.push(PlannedListener {
                addr,
                sites: Vec::new(),
                spec: ListenerSpec {
                    tls: None,
                    http2: false,
                    handler: Handler::Redirect(redirect),
                    grace,
                },
                socket: bind_or_reuse(current, &key, addr).await?,
            });
        }

        let admin = if config.admin.disabled {
            PlannedAdmin::Disabled
        } else if current.is_some_and(|c| c.admin.is_some() && c.config.admin == config.admin) {
            PlannedAdmin::Keep
        } else {
            let addr = parse_listen_address(&config.admin.listen).map_err(Error::Config)?;
            let listener = TcpListener::bind(addr).await.map_err(|e| {
                Error::Io(format!(
                    "cannot listen on the admin address {}: {e}",
                    config.admin.listen
                ))
            })?;
            let local = listener
                .local_addr()
                .map_err(|e| Error::Io(e.to_string()))?;
            PlannedAdmin::New(listener, local)
        };

        Ok(Plan {
            config,
            php_config,
            listeners,
            admin,
            hub,
            acme,
            metrics,
        })
    }

    /// Serves the plan; listeners the plan doesn't reuse stop accepting.
    fn commit(&self, plan: Plan, previous: Option<State>) -> State {
        let grace = plan
            .config
            .grace_period
            .map_or(DEFAULT_GRACE_PERIOD, |d| d.0);
        let (mut old_listeners, mut old_admin, mut retired, old_hub) = match previous {
            Some(state) => (
                state.listeners.into_iter().map(Some).collect::<Vec<_>>(),
                state.admin,
                state.retired,
                state.hub,
            ),
            None => (Vec::new(), None, Vec::new(), None),
        };
        retired.retain(|handle| !handle.is_finished());

        let mut site_addrs = vec![Vec::new(); plan.config.sites.len()];
        let mut listeners = Vec::new();
        for planned in plan.listeners {
            let running = match planned.socket {
                Socket::Reuse(index) => {
                    let running = old_listeners[index]
                        .take()
                        .expect("a running listener is reused once");
                    running.listener.replace(planned.spec);
                    running
                }
                Socket::New(socket, local) => {
                    let listener = Listener::new(planned.spec);
                    let token = self.shutdown.child_token();
                    tracing::info!(address = %local, "listening");
                    let handle =
                        tokio::spawn(http_server::serve(socket, listener.clone(), token.clone()));
                    Running {
                        addr: planned.addr,
                        local,
                        listener,
                        token,
                        handle,
                    }
                }
            };
            for index in planned.sites {
                site_addrs[index].push(running.local);
            }
            listeners.push(running);
        }
        for old in old_listeners.into_iter().flatten() {
            old.retire(&mut retired);
        }

        let admin_spec = || ListenerSpec {
            tls: None,
            http2: false,
            handler: Handler::Admin(Arc::new(Admin {
                ctl: self.weak.clone(),
            })),
            grace,
        };
        let admin = match plan.admin {
            PlannedAdmin::Disabled => None,
            PlannedAdmin::Keep => old_admin
                .take()
                .inspect(|a| a.listener.replace(admin_spec())),
            PlannedAdmin::New(socket, local) => {
                let listener = Listener::new(admin_spec());
                let token = self.shutdown.child_token();
                tracing::info!(address = %local, "admin endpoint started");
                let handle =
                    tokio::spawn(http_server::serve(socket, listener.clone(), token.clone()));
                Some(Running {
                    addr: local,
                    local,
                    listener,
                    token,
                    handle,
                })
            }
        };
        if let Some(old) = old_admin {
            old.retire(&mut retired);
        }

        if let Some((old_config, old)) = old_hub
            && plan
                .hub
                .as_ref()
                .is_none_or(|(new_config, _)| new_config != &old_config)
        {
            // Subscribers of a replaced hub reconnect to the new one.
            old.closed.cancel();
        }

        *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = Snapshot {
            site_addrs,
            admin_addr: admin.as_ref().map(|a| a.local),
            metrics: plan.metrics.clone(),
            shutdown_delay: plan.config.shutdown_delay.map_or(Duration::ZERO, |d| d.0),
        };

        State {
            config: plan.config,
            php_config: plan.php_config,
            listeners,
            admin,
            retired,
            hub: plan.hub,
            acme: plan.acme,
            metrics: plan.metrics,
        }
    }

    async fn shutdown(&self) {
        let delay = self.snapshot().shutdown_delay;
        if !delay.is_zero() {
            tracing::info!(?delay, "shutdown delay started");
            tokio::time::sleep(delay).await;
        }

        let Some(state) = self.state.lock().await.take() else {
            return;
        };
        if let Some((_, hub)) = &state.hub {
            hub.closed.cancel();
        }
        self.shutdown.cancel();
        let handles = state
            .listeners
            .into_iter()
            .chain(state.admin)
            .map(|r| r.handle)
            .chain(state.retired);
        for handle in handles {
            let _ = handle.await;
        }
        drop(state.acme);

        let _ = tokio::task::spawn_blocking(frankenphp::shutdown).await;
    }
}

async fn wait_for_signal(app: &App) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
        loop {
            tokio::select! {
                _ = term.recv() => return,
                _ = int.recv() => return,
                _ = hup.recv() => {
                    tracing::info!("SIGHUP received, reloading the configuration");
                    if let Err(e) = app.reload_config_file().await {
                        tracing::error!(error = %e, "reload failed, keeping the running configuration");
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = app;
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// The socket of a planned listener: the running one on the same address
/// (port 0 excepted), or a new one.
async fn bind_or_reuse(
    current: Option<&State>,
    key: &str,
    addr: SocketAddr,
) -> Result<Socket, Error> {
    if addr.port() != 0
        && let Some(index) = current.and_then(|c| c.listeners.iter().position(|r| r.addr == addr))
    {
        return Ok(Socket::Reuse(index));
    }
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| Error::Io(format!("cannot listen on {key}: {e}")))?;
    let local = listener
        .local_addr()
        .map_err(|e| Error::Io(e.to_string()))?;
    Ok(Socket::New(listener, local))
}

/// The HTTP to HTTPS redirect listener of automatic HTTPS, unless disabled
/// or a configured listener already uses the HTTP port.
fn redirect_listener(
    config: &Config,
    listeners: &[PlannedListener],
    site_ports: &[Option<u16>],
) -> Result<Option<(SocketAddr, Redirect)>, Error> {
    if config.auto_https == AutoHttps::DisableRedirects {
        return Ok(None);
    }
    let mut targets = Vec::new();
    for (site, port) in config.sites.iter().zip(site_ports) {
        let (Some(acme), Some(port)) = (site.tls.as_ref().and_then(|t| t.acme.as_ref()), port)
        else {
            continue;
        };
        let domains = if acme.domains.is_empty() {
            &site.hosts
        } else {
            &acme.domains
        };
        targets.extend(domains.iter().map(|d| (d.clone(), *port)));
    }
    if targets.is_empty() {
        return Ok(None);
    }
    let port = config.http_port.unwrap_or(DEFAULT_HTTP_PORT);
    let addr = parse_listen_address(&format!(":{port}")).map_err(Error::Config)?;
    if listeners.iter().any(|l| l.addr.port() == port) {
        tracing::info!(
            port,
            "a site listens on the HTTP port, no HTTPS redirect listener"
        );
        return Ok(None);
    }
    Ok(Some((addr, Redirect { targets })))
}

fn hidden_config_files(config_path: Option<&Path>) -> Vec<String> {
    let Some(path) = config_path else {
        return Vec::new();
    };
    let mut hidden = Vec::new();
    let absolute = absolutize(&path.to_string_lossy());
    hidden.push(absolute.clone());
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        let canonical = canonical.to_string_lossy().into_owned();
        if canonical != absolute {
            hidden.push(canonical);
        }
    }
    hidden
}

pub(crate) fn absolutize(path: &str) -> String {
    if path.starts_with('/') {
        return frankenphp::cgi::clean_path(path);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    frankenphp::cgi::clean_path(&format!("{}/{path}", cwd.display()))
}

/// Upstream `createUniqueWorkerName`: on collision, qualify with the server
/// name first, then append a numeric suffix.
fn unique_worker_name(used: &mut HashSet<String>, base: String, server_name: &str) -> String {
    let mut server_name = server_name;
    let mut name = base.clone();
    let mut suffix = 0;
    loop {
        if used.insert(name.clone()) {
            return name;
        }
        if !server_name.is_empty() {
            name = format!("{server_name}:{base}");
            server_name = "";
            continue;
        }
        suffix += 1;
        name = format!("{base}_{suffix}");
    }
}

fn worker_config(worker: &WorkerToml, file: String, name: String) -> frankenphp::WorkerConfig {
    let mut config = frankenphp::WorkerConfig::new(file)
        .name(name)
        .num(worker.num)
        .max_threads(worker.max_threads)
        .watch(worker.watch_patterns());
    for (k, v) in &worker.env {
        config = config.env(k.clone(), v.clone());
    }
    if let Some(max) = worker.max_consecutive_failures {
        config = config.max_consecutive_failures(max);
    }
    config
}

fn site_name(site: &SiteConfig) -> String {
    site.name
        .clone()
        .or_else(|| site.hosts.first().cloned())
        .or_else(|| site.listen.first().cloned())
        .unwrap_or_default()
}

fn build(
    config: &Config,
    hidden: &[String],
    routes: &NativeRoutes,
    hub: Option<&MercureMount>,
) -> Result<(frankenphp::Config, Vec<Arc<Site>>), Error> {
    let global = &config.frankenphp;
    let mut used_names = HashSet::new();
    let mut workers = Vec::new();

    for worker in &global.workers {
        let file = absolutize(&worker.file);
        let name = unique_worker_name(
            &mut used_names,
            worker.name.clone().unwrap_or_else(|| file.clone()),
            "",
        );
        workers.push(worker_config(worker, file, name));
    }

    let mut sites = Vec::new();
    // (topic, patterns) of each site with hot reload.
    let mut hot_reload_groups: Vec<(String, Vec<String>)> = Vec::new();
    for site in &config.sites {
        let name = site_name(site);
        let root = absolutize(site.root.as_deref().unwrap_or("."));
        let resolve = site.resolve_root_symlink.unwrap_or(true);
        let resolved_root = if resolve {
            std::fs::canonicalize(&root)
                .map_err(|e| {
                    Error::Config(format!("unable to resolve root symlink of {root:?}: {e}"))
                })?
                .to_string_lossy()
                .into_owned()
        } else {
            root.clone()
        };

        let split = site
            .split
            .clone()
            .unwrap_or_else(|| vec![".php".to_owned()]);
        let mut env: BTreeMap<String, String> = site.env.clone();
        if let Some((topic, patterns)) = site.hot_reload_settings() {
            let topic = topic.unwrap_or_else(|| default_hot_reload_topic(&name, &root, &patterns));
            env.insert(
                "FRANKENPHP_HOT_RELOAD".to_owned(),
                format!("/.well-known/mercure?match={}", query_escape(&topic)),
            );
            hot_reload_groups.push((topic, patterns));
        }
        let server = frankenphp::Server::new(resolved_root)?
            .with_split_path(split.clone())?
            .with_env(env)
            .with_name(name.clone());

        let mut worker_matches = Vec::new();
        for worker in &site.workers {
            let mut file = if worker.file.starts_with('/') {
                frankenphp::cgi::clean_path(&worker.file)
            } else {
                frankenphp::cgi::clean_path(&format!("{root}/{}", worker.file))
            };
            if resolve && let Ok(resolved) = std::fs::canonicalize(&file) {
                file = resolved.to_string_lossy().into_owned();
            }
            let worker_name = unique_worker_name(
                &mut used_names,
                worker.name.clone().unwrap_or_else(|| file.clone()),
                &name,
            );
            let mut wc = worker_config(worker, file, worker_name).server(&server);
            if !worker.match_paths.is_empty() {
                let matcher = PathMatcher::new(&worker.match_paths);
                worker_matches.extend(worker.match_paths.iter().cloned());
                wc = wc.matcher(move |parts| matcher.matches_raw(parts.uri.path()));
            }
            workers.push(wc);
        }

        let file_server = match &site.file_server {
            None | Some(FileServerValue::Enabled(true)) => Some(FileServerOptions::default()),
            Some(FileServerValue::Enabled(false)) => None,
            Some(FileServerValue::Options(options)) => Some(options.clone()),
        }
        .map(|options| {
            let mut hide = options.hide;
            hide.extend(hidden.iter().cloned());
            FileServer::new(&root, hide, options.precompressed, options.index_names)
        });

        let index = match site.index.as_deref() {
            Some("off") => None,
            Some(index) => Some(index.to_owned()),
            None => Some("index.php".to_owned()),
        };

        let body_timeout = site
            .request_body_timeout
            .map_or(DEFAULT_REQUEST_BODY_TIMEOUT, |d| d.0);

        let php = PhpServer::new(
            server,
            PhpServerOptions {
                root,
                split,
                index,
                try_files: site.try_files.clone(),
                file_server,
                worker_matches,
                body_timeout: (!body_timeout.is_zero()).then_some(body_timeout),
                max_body_size: site.max_body_size.map(|s| s.0),
                no_php: site.no_php.clone(),
            },
        );

        sites.push(Arc::new(Site {
            php,
            hosts: site.hosts.clone(),
            compression: site.compression.unwrap_or(true),
            access_log: site.access_log,
            routes: routes.clone(),
            deny: PathMatcher::new(&site.deny),
            mercure: hub.filter(|_| site.mercure_enabled(config)).cloned(),
        }));
    }

    // One watcher group per site: a change is published to the topic of the
    // sites whose patterns match it only.
    let hot_reload: Vec<frankenphp::HotReload> = match hub {
        Some(mount) => hot_reload_groups
            .into_iter()
            .map(|(topic, patterns)| {
                let hub = mount.hub.clone();
                frankenphp::HotReload {
                    patterns,
                    on_change: Arc::new(move |paths: &[PathBuf]| {
                        let paths: Vec<String> = paths
                            .iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect();
                        if let Err(e) = hub.publish_json(&topic, &paths) {
                            tracing::error!(error = ?e, "error publishing hot reloading Mercure update");
                        }
                    }),
                }
            })
            .collect(),
        None => Vec::new(),
    };

    let php_config = frankenphp::Config {
        num_threads: global.num_threads.filter(|&n| n > 0),
        max_threads: match global.max_threads {
            None | Some(MaxThreadsValue::Count(0)) => frankenphp::MaxThreads::Unset,
            Some(MaxThreadsValue::Count(n)) => frankenphp::MaxThreads::Count(n),
            Some(MaxThreadsValue::Auto) => frankenphp::MaxThreads::Auto,
        },
        php_ini: global
            .php_ini
            .iter()
            .map(|(k, v)| (k.clone(), v.0.clone()))
            .collect(),
        workers,
        max_wait_time: global.max_wait_time.map(|d| d.0).filter(|d| !d.is_zero()),
        max_idle_time: global.max_idle_time.map(|d| d.0),
        max_requests: global.max_requests,
        mercure_hub: hub.map(|m| Arc::new(m.hub.clone()) as frankenphp::SharedMercureHub),
        hot_reload,
        ..Default::default()
    };

    Ok((php_config, sites))
}

/// Sites sharing a listen address share one listener; port 0 always gets its own.
fn group_listeners(config: &Config, sites: Vec<Arc<Site>>) -> Result<Vec<ListenerGroup>, Error> {
    let mut groups: Vec<ListenerGroup> = Vec::new();
    for (index, (site_config, site)) in config.sites.iter().zip(sites).enumerate() {
        let protocols = site_config
            .protocols
            .clone()
            .unwrap_or_else(|| vec!["h1".to_owned(), "h2".to_owned()]);
        let http2 = protocols.iter().any(|p| p == "h2");
        let h2c = protocols.iter().any(|p| p == "h2c");
        let tls = site_config
            .tls
            .as_ref()
            .map(|t| match (&t.cert, &t.key, &t.acme) {
                (Some(cert), Some(key), _) => TlsSpec::Files(
                    PathBuf::from(absolutize(cert)),
                    PathBuf::from(absolutize(key)),
                ),
                (_, _, acme) => TlsSpec::Acme(AcmeSettings::resolve(
                    acme.as_ref().expect("validated TLS configuration"),
                    &site_config.hosts,
                )),
            });

        for listen in &site_config.listen {
            let addr = parse_listen_address(listen).map_err(Error::Config)?;
            let shared = addr.port() != 0;
            if shared && let Some(group) = groups.iter_mut().find(|g| g.addr == addr) {
                if group.tls != tls {
                    return Err(Error::Config(format!(
                        "sites listening on {listen} must use the same TLS configuration"
                    )));
                }
                group.sites.push((index, site.clone()));
                continue;
            }
            groups.push(ListenerGroup {
                key: listen.clone(),
                addr,
                sites: vec![(index, site.clone())],
                tls: tls.clone(),
                http2,
                h2c,
            });
        }
    }
    Ok(groups)
}

/// Upstream derives the default topic from a hash of the module
/// configuration; this one hashes the site name, root and patterns.
fn default_hot_reload_topic(name: &str, root: &str, patterns: &[String]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("{name}\n{root}\n{}", patterns.join("\n")).bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("https://frankenphp.dev/hot-reload/{hash:016x}")
}

/// Go's `url.QueryEscape`.
fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names_like_upstream() {
        let mut used = HashSet::new();
        assert_eq!(unique_worker_name(&mut used, "w".into(), ""), "w");
        assert_eq!(unique_worker_name(&mut used, "w".into(), "site"), "site:w");
        assert_eq!(unique_worker_name(&mut used, "w".into(), "site"), "w_1");
        assert_eq!(unique_worker_name(&mut used, "w".into(), ""), "w_2");
    }

    #[test]
    fn hot_reload_topic_and_escaping() {
        let topic = default_hot_reload_topic("site", "/srv", &["*.php".to_owned()]);
        assert!(topic.starts_with("https://frankenphp.dev/hot-reload/"));
        assert_eq!(topic.len(), "https://frankenphp.dev/hot-reload/".len() + 16);
        assert_eq!(
            topic,
            default_hot_reload_topic("site", "/srv", &["*.php".to_owned()])
        );
        assert_eq!(
            query_escape("https://a.b/c d?e=f"),
            "https%3A%2F%2Fa.b%2Fc+d%3Fe%3Df"
        );
    }
}
