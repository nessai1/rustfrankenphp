//! Process-wide PHP runtime: the main PHP thread, the PHP threads, workers and
//! request dispatch.
//!
//! PHP keeps global state per process, so there is at most one runtime at a
//! time. `init` and `shutdown` may be called repeatedly.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex, RwLock};

use crate::context::RequestContext;
use crate::error::{Error, Rejection};
use crate::metrics::{self, Metrics};
use crate::scaling::Scaler;
use crate::thread::{Handler, PhpThread, ThreadState};
use crate::worker::{ServerHook, Worker, WorkerConfig};

/// Upper bound of `max_threads`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaxThreads {
    /// Same as the number of threads started at boot.
    #[default]
    Unset,
    /// Autoscale up to this many threads in total.
    Count(usize),
    /// Derive the limit from the available memory and `memory_limit`.
    Auto,
}

/// Runtime configuration.
#[derive(Clone, Default)]
pub struct Config {
    /// Number of threads serving requests no worker serves. Worker threads come
    /// on top. Defaults to twice the number of CPUs minus the worker threads.
    pub num_threads: Option<usize>,
    pub max_threads: MaxThreads,
    /// php.ini overrides applied at startup.
    pub php_ini: BTreeMap<String, String>,
    pub workers: Vec<WorkerConfig>,
    /// Hub receiving `mercure_publish()` updates when neither the request nor
    /// the worker sets one.
    pub mercure_hub: Option<crate::mercure::SharedMercureHub>,
    /// Servers to register: unnamed ones are named `server_<index>`.
    pub servers: Vec<crate::server::Server>,
    /// Time a request may wait for a thread before 503; `None` waits forever.
    pub max_wait_time: Option<Duration>,
    /// Idle time before an autoscaled thread is deactivated (default 5s).
    pub max_idle_time: Option<Duration>,
    /// Requests after which a thread restarts to free its memory; 0 disables.
    pub max_requests: u64,
    pub metrics: Option<Arc<dyn Metrics>>,
    /// Hot reload: watched files whose changes are reported to the host (for
    /// example to push a reload event to browsers). Implies `opcache.revalidate_freq=0`.
    /// Hot reload groups: each group's callback receives the changed files
    /// matching its patterns.
    pub hot_reload: Vec<HotReload>,
}

/// Files watched for hot reload and the callback receiving the changed paths.
#[derive(Clone)]
pub struct HotReload {
    pub patterns: Vec<String>,
    pub on_change: HotReloadFn,
}

/// Callback receiving the paths changed since the last hot reload event.
pub type HotReloadFn = Arc<dyn Fn(&[std::path::PathBuf]) + Send + Sync>;

impl std::fmt::Debug for HotReload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotReload")
            .field("patterns", &self.patterns)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("num_threads", &self.num_threads)
            .field("max_threads", &self.max_threads)
            .field("php_ini", &self.php_ini)
            .field("workers", &self.workers)
            .field("max_wait_time", &self.max_wait_time)
            .field("max_idle_time", &self.max_idle_time)
            .field("max_requests", &self.max_requests)
            .finish_non_exhaustive()
    }
}

const DEFAULT_MAX_IDLE_TIME: Duration = Duration::from_secs(5);
/// Time threads get to stop before force-kill is armed.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(30);
const REBOOT_GRACE_PERIOD: Duration = Duration::from_secs(6);

pub(crate) struct Runtime {
    pub regular: Arc<crate::pool::Pool>,
    regular_threads: Mutex<Vec<usize>>,
    pub workers: Vec<Arc<Worker>>,
    workers_by_name: HashMap<String, Arc<Worker>>,
    global_workers_by_path: HashMap<String, Arc<Worker>>,
    server_workers_by_path: HashMap<(u64, String), Arc<Worker>>,
    server_matchers: HashMap<u64, Vec<Arc<Worker>>>,
    pub max_requests: u64,
    pub max_wait: Option<Duration>,
    pub max_idle: Duration,
    pub num_threads: usize,
    max_threads: AtomicUsize,
    max_threads_auto: bool,
    threads: RwLock<Vec<Arc<PhpThread>>>,
    watcher_enabled: AtomicBool,
    /// Collects worker boot failures while `init` runs.
    startup_failures: Mutex<Option<Vec<Error>>>,
    accepting: AtomicBool,
    scaler: Mutex<Option<Scaler>>,
    server_shutdown_hooks: Vec<ServerHook>,
    php_ini: Mutex<BTreeMap<String, String>>,
    hot_reload: bool,
    pub mercure_hub: Option<crate::mercure::SharedMercureHub>,
}

impl Runtime {
    pub fn thread(&self, index: usize) -> Option<Arc<PhpThread>> {
        self.threads.read().get(index).cloned()
    }

    pub fn threads(&self) -> Vec<Arc<PhpThread>> {
        self.threads.read().clone()
    }

    pub fn max_threads(&self) -> usize {
        self.max_threads.load(Ordering::Relaxed)
    }

    pub fn attach_regular(&self, index: usize) {
        let mut threads = self.regular_threads.lock();
        if !threads.contains(&index) {
            threads.push(index);
        }
    }

    pub fn detach_regular(&self, index: usize) {
        self.regular_threads.lock().retain(|&i| i != index);
    }

    pub fn watcher_enabled(&self) -> bool {
        self.watcher_enabled.load(Ordering::Relaxed)
    }

    pub fn set_watcher_enabled(&self, enabled: bool) {
        self.watcher_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Records a worker boot failure during `init`. Returns false once init is over.
    pub fn report_startup_failure(&self, error: Error) -> bool {
        match &mut *self.startup_failures.lock() {
            Some(failures) => {
                failures.push(error);
                true
            }
            None => false,
        }
    }

    pub fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    pub fn hot_reload(&self) -> bool {
        self.hot_reload
    }

    pub fn worker_by_name(&self, name: &str) -> Option<Arc<Worker>> {
        self.workers_by_name.get(name).cloned()
    }

    /// Worker whose file is the requested script, scoped to the server first.
    pub fn worker_by_path(&self, server_id: u64, script_filename: &str) -> Option<Arc<Worker>> {
        self.server_workers_by_path
            .get(&(server_id, script_filename.to_owned()))
            .or_else(|| self.global_workers_by_path.get(script_filename))
            .cloned()
    }

    /// First worker of the server whose matcher accepts the request.
    pub fn worker_by_matcher(
        &self,
        server_id: u64,
        parts: &http::request::Parts,
    ) -> Option<Arc<Worker>> {
        self.server_matchers
            .get(&server_id)?
            .iter()
            .find(|w| w.matcher.as_ref().is_some_and(|m| m(parts)))
            .cloned()
    }

    /// Queues a request on its worker or on the regular threads and waits until a thread accepts it.
    pub async fn dispatch(&self, ctx: Arc<RequestContext>) -> Result<(), Rejection> {
        let metrics = metrics::get();
        match ctx.worker.clone() {
            Some(worker) => {
                metrics.start_worker_request(&worker.name);
                metrics.queued_worker_request(&worker.name);
                let result = worker
                    .pool
                    .dispatch(ctx, self.max_wait, || self.request_scaling(Some(&worker)))
                    .await;
                metrics.dequeued_worker_request(&worker.name);
                if result.is_err() {
                    metrics.stop_worker_request(&worker.name, Duration::ZERO);
                }
                result
            }
            None => {
                metrics.start_request();
                metrics.queued_request();
                let result = self
                    .regular
                    .dispatch(ctx, self.max_wait, || self.request_scaling(None))
                    .await;
                metrics.dequeued_request();
                if result.is_err() {
                    metrics.stop_request();
                }
                result
            }
        }
    }

    fn request_scaling(&self, worker: Option<&Arc<Worker>>) {
        if worker.is_some_and(|w| w.is_at_thread_limit()) {
            return;
        }
        if let Some(scaler) = &*self.scaler.lock() {
            scaler.request(worker.cloned());
        }
    }

    /// A reserved slot, or `None` when every slot is in use.
    pub fn reserved_thread(&self) -> Option<Arc<PhpThread>> {
        self.threads
            .read()
            .iter()
            .find(|t| t.state() == ThreadState::Reserved)
            .cloned()
    }

    /// An inactive thread, or `None`.
    pub fn inactive_thread(&self) -> Option<Arc<PhpThread>> {
        self.threads
            .read()
            .iter()
            .find(|t| t.state() == ThreadState::Inactive)
            .cloned()
    }

    /// Converts an inactive thread, or boots a reserved one, to the handler.
    pub fn add_thread(self: &Arc<Self>, handler: Handler) -> Result<Arc<PhpThread>, Error> {
        if let Some(thread) = self.inactive_thread()
            && thread.request_transition(self, handler.clone())
        {
            return Ok(thread);
        }

        let thread = self
            .reserved_thread()
            .ok_or_else(|| Error::Config("max_threads reached".into()))?;
        thread.boot(self, handler)?;
        Ok(thread)
    }
}

static RUNTIME: RwLock<Option<Arc<Runtime>>> = RwLock::new(None);

/// Queue of the regular threads. It outlives runtime instances, like the
/// upstream channel: a request queued during a reload is served by the threads
/// of the next instance.
static REGULAR_POOL: std::sync::LazyLock<Arc<crate::pool::Pool>> = std::sync::LazyLock::new(crate::pool::Pool::new);

/// Serializes init, shutdown and restarts.
static LIFECYCLE: Mutex<()> = Mutex::new(());

/// Held by the autoscaler while it adds or removes a thread, and by a reboot
/// for its whole duration (upstream `scalingMu`): a thread booted while the
/// main PHP thread restarts would use the TSRM state being torn down.
pub(crate) static SCALING: Mutex<()> = Mutex::new(());

pub(crate) fn runtime() -> Option<Arc<Runtime>> {
    RUNTIME.read().clone()
}

pub(crate) fn thread(index: usize) -> Option<Arc<PhpThread>> {
    RUNTIME.read().as_ref()?.thread(index)
}

// ---------------------------------------------------------------------------
// Main PHP thread

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MainPhase {
    Reserved,
    Starting,
    Ready,
    Rebooting,
    Done,
}

static MAIN_PHASE: Mutex<MainPhase> = Mutex::new(MainPhase::Reserved);
static MAIN_CHANGED: Condvar = Condvar::new();

fn set_main_phase(phase: MainPhase) {
    *MAIN_PHASE.lock() = phase;
    MAIN_CHANGED.notify_all();
}

fn wait_main_phase(wanted: &[MainPhase]) -> MainPhase {
    let mut phase = MAIN_PHASE.lock();
    while !wanted.contains(&phase) {
        MAIN_CHANGED.wait(&mut phase);
    }
    *phase
}

/// Called on the main PHP thread once PHP module startup is complete. Blocks
/// until the runtime stops or reboots.
pub(crate) fn main_thread_ready() {
    if let Some(rt) = runtime()
        && rt.max_threads_auto
    {
        // SAFETY: reads PG(memory_limit) on the main PHP thread.
        let memory_limit =
            i64::from(unsafe { frankenphp_sys::frankenphp_get_current_memory_limit() });
        let available = crate::memory::available();
        let max = if memory_limit <= 0 || available == 0 {
            rt.num_threads * 2
        } else {
            ((available / memory_limit as u64) as usize).max(rt.num_threads)
        };
        tracing::debug!(max_threads = max, "Automatic thread limit");
        rt.max_threads
            .store(max.max(rt.num_threads), Ordering::Relaxed);
    }

    set_main_phase(MainPhase::Ready);
    wait_main_phase(&[MainPhase::Done, MainPhase::Rebooting]);
}

pub(crate) fn main_thread_stopped() {
    set_main_phase(MainPhase::Reserved);
}

/// php.ini overrides serialized as `key=value\n` lines.
pub(crate) fn php_ini_overrides(disable_timeouts: bool) -> String {
    let Some(rt) = runtime() else {
        return String::new();
    };
    let mut ini = rt.php_ini.lock();
    if disable_timeouts {
        // Timeouts are broken with ZTS without ZEND_MAX_EXECUTION_TIMERS: https://bugs.php.net/bug.php?id=79464
        ini.insert("max_execution_time".into(), "0".into());
        ini.insert("max_input_time".into(), "-1".into());
    }

    ini.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
}

fn start_main_thread(num_threads: usize) -> Result<(), Error> {
    set_main_phase(MainPhase::Starting);

    // SAFETY: starts the detached main PHP thread, which calls back into
    // main_thread_ready() once PHP is initialized.
    if unsafe { frankenphp_sys::frankenphp_new_main_thread(num_threads as i32) } != 0 {
        set_main_phase(MainPhase::Reserved);
        return Err(Error::MainThreadCreation);
    }

    wait_main_phase(&[MainPhase::Ready]);
    Ok(())
}

fn stop_main_thread(phase: MainPhase) {
    set_main_phase(phase);
    wait_main_phase(&[MainPhase::Reserved]);
}

// ---------------------------------------------------------------------------
// Configuration checks

fn check_php_config() -> Result<(), Error> {
    // SAFETY: plain value getters.
    let (version, config) = unsafe {
        (
            frankenphp_sys::frankenphp_get_version(),
            frankenphp_sys::frankenphp_get_config(),
        )
    };

    if version.version_id < 80200 {
        return Err(Error::InvalidPhpVersion);
    }
    if !config.zts {
        return Err(Error::NotZts);
    }
    if config.zend_signals {
        return Err(Error::ZendSignals);
    }
    if !config.zend_max_execution_timers && cfg!(target_os = "linux") {
        tracing::warn!(
            "Zend Max Execution Timers are not enabled, timeouts (e.g. \"max_execution_time\") are disabled, \
			 recompile PHP with the \"--enable-zend-max-execution-timers\" configuration option to fix this issue"
        );
    }

    Ok(())
}

fn max_procs() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() * 2)
        .unwrap_or(2)
}

/// Thread budget, port of upstream `calculateMaxThreads`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ThreadBudget {
    /// Threads started at boot, workers included.
    pub num_threads: usize,
    pub max_threads: usize,
    pub max_threads_auto: bool,
    /// Threads of each worker, in declaration order.
    pub worker_nums: Vec<usize>,
}

pub(crate) fn calculate_max_threads(
    config: &Config,
    max_procs: usize,
) -> Result<ThreadBudget, Error> {
    let mut num_workers = 0;
    let mut max_threads_from_workers = 0;
    let mut worker_nums = Vec::with_capacity(config.workers.len());

    let opt_max = match config.max_threads {
        MaxThreads::Count(n) => n,
        _ => 0,
    };

    for w in &config.workers {
        let num = if w.num == 0 { max_procs } else { w.num };
        worker_nums.push(num);
        num_workers += num;

        if w.max_threads > 0 {
            if w.max_threads < num {
                return Err(Error::Config(format!(
                    "worker max_threads ({}) must be greater or equal to worker num ({num}) ({:?})",
                    w.max_threads, w.file
                )));
            }
            if opt_max > 0 && w.max_threads > opt_max {
                return Err(Error::Config(format!(
                    "worker max_threads ({}) cannot be greater than total max_threads ({opt_max}) ({:?})",
                    w.max_threads, w.file
                )));
            }
            max_threads_from_workers += w.max_threads - num;
        }
    }

    let mut num_threads = config.num_threads.unwrap_or(0);
    if num_threads > 0 {
        num_threads += num_workers;
    }

    let num_threads_is_set = num_threads > 0;
    let max_threads_auto = config.max_threads == MaxThreads::Auto;
    let mut max_threads_is_set = config.max_threads != MaxThreads::Unset;
    let mut max_threads = opt_max;

    if !max_threads_is_set && max_threads_from_workers > 0 {
        max_threads_is_set = true;
        max_threads = if num_threads_is_set {
            num_threads + max_threads_from_workers
        } else {
            num_workers + 1 + max_threads_from_workers
        };
    }

    let budget = |num_threads, max_threads| ThreadBudget {
        num_threads,
        max_threads,
        max_threads_auto,
        worker_nums: worker_nums.clone(),
    };

    if num_threads_is_set && !max_threads_is_set {
        return Ok(budget(num_threads, num_threads));
    }

    if max_threads_is_set && !num_threads_is_set {
        let num_threads = num_workers + 1;
        if !max_threads_auto && num_threads > max_threads {
            return Err(Error::Config(format!(
                "max_threads ({max_threads}) must be greater than the number of worker threads ({num_workers})"
            )));
        }
        return Ok(budget(
            num_threads,
            if max_threads_auto {
                num_threads
            } else {
                max_threads
            },
        ));
    }

    if !num_threads_is_set {
        let num_threads = if num_workers >= max_procs {
            num_workers + 1
        } else {
            max_procs
        };
        return Ok(budget(num_threads, num_threads));
    }

    if !max_threads_auto && max_threads < num_threads {
        if num_workers > 0 {
            return Err(Error::Config(format!(
                "max_threads ({max_threads}) must be greater than or equal to num_threads ({}) plus the worker threads ({num_workers})",
                num_threads - num_workers
            )));
        }
        return Err(Error::Config(format!(
            "max_threads ({max_threads}) must be greater than or equal to num_threads ({num_threads})"
        )));
    }

    Ok(budget(
        num_threads,
        if max_threads_auto {
            num_threads
        } else {
            max_threads
        },
    ))
}

struct WorkerRegistry {
    workers: Vec<Arc<Worker>>,
    by_name: HashMap<String, Arc<Worker>>,
    global_by_path: HashMap<String, Arc<Worker>>,
    server_by_path: HashMap<(u64, String), Arc<Worker>>,
    server_matchers: HashMap<u64, Vec<Arc<Worker>>>,
}

fn build_workers(config: &Config, nums: &[usize]) -> Result<WorkerRegistry, Error> {
    let mut registry = WorkerRegistry {
        workers: Vec::new(),
        by_name: HashMap::new(),
        global_by_path: HashMap::new(),
        server_by_path: HashMap::new(),
        server_matchers: HashMap::new(),
    };

    for (w, &num) in config.workers.iter().zip(nums) {
        let worker = Arc::new(Worker::new(w, num)?);
        let server_id = worker.server.as_ref().map(|s| s.id());

        match server_id {
            None => {
                if registry.global_by_path.contains_key(&worker.file_name) {
                    return Err(Error::Config(format!(
                        "two global workers cannot have the same filename: {:?}",
                        worker.file_name
                    )));
                }
                if worker.matcher.is_some() {
                    return Err(Error::Config(format!(
                        "worker {:?} has a request matcher but no server scope, use a server scope",
                        worker.name
                    )));
                }
            }
            Some(id) => {
                if worker.matcher.is_none()
                    && registry
                        .server_by_path
                        .contains_key(&(id, worker.file_name.clone()))
                {
                    return Err(Error::Config(format!(
                        "two workers in a server cannot have the same filename: {:?}",
                        worker.file_name
                    )));
                }
            }
        }

        if registry.by_name.contains_key(&worker.name) {
            return Err(Error::Config(format!(
                "two workers cannot have the same name: {:?}",
                worker.name
            )));
        }

        registry.by_name.insert(worker.name.clone(), worker.clone());
        match server_id {
            None => {
                registry
                    .global_by_path
                    .insert(worker.file_name.clone(), worker.clone());
                registry
                    .global_by_path
                    .insert(worker.declared_file_name.clone(), worker.clone());
            }
            Some(id) => {
                if worker.matcher.is_some() {
                    registry
                        .server_matchers
                        .entry(id)
                        .or_default()
                        .push(worker.clone());
                } else {
                    registry
                        .server_by_path
                        .insert((id, worker.file_name.clone()), worker.clone());
                    registry
                        .server_by_path
                        .insert((id, worker.declared_file_name.clone()), worker.clone());
                }
            }
        }

        if let Some(handle) = &w.extension {
            handle.attach(&worker);
        }

        registry.workers.push(worker);
    }

    Ok(registry)
}

/// Checks a configuration without starting anything.
pub fn validate(config: &Config) -> Result<(), Error> {
    let budget = calculate_max_threads(config, max_procs())?;
    build_workers(config, &budget.worker_nums)?;
    crate::watcher::validate(config)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Lifecycle

/// PHP extensions registered with [`register_extension`], as addresses.
static EXTENSIONS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static EXTENSIONS_REGISTERED: std::sync::Once = std::sync::Once::new();

/// Registers a PHP extension compiled into the binary (a `zend_module_entry`).
/// It must be called before the first [`init`] or CLI execution; later
/// registrations are ignored, like upstream.
///
/// # Safety
/// `entry` must point to a valid `zend_module_entry` that lives for the
/// whole process.
pub unsafe fn register_extension(entry: *mut std::ffi::c_void) {
    EXTENSIONS.lock().push(entry as usize);
}

/// Hands the registered extensions to PHP, once per process.
pub(crate) fn register_extensions() {
    EXTENSIONS_REGISTERED.call_once(|| {
        let extensions = std::mem::take(&mut *EXTENSIONS.lock());
        if extensions.is_empty() {
            return;
        }
        // C keeps the array: it lives for the whole process.
        let array: &'static mut [*mut frankenphp_sys::zend_module_entry] = Box::leak(
            extensions
                .into_iter()
                .map(|e| e as *mut frankenphp_sys::zend_module_entry)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        // SAFETY: the entries are valid per register_extension's contract.
        unsafe { frankenphp_sys::register_extensions(array.as_mut_ptr(), array.len() as i32) };
    });
}

/// Starts PHP, the request threads and the workers.
pub fn init(config: Config) -> Result<(), Error> {
    let _lifecycle = LIFECYCLE.lock();
    register_extensions();

    if RUNTIME.read().is_some() {
        return Err(Error::AlreadyStarted);
    }

    check_php_config()?;

    let budget = calculate_max_threads(&config, max_procs())?;
    let registry = build_workers(&config, &budget.worker_nums)?;
    crate::watcher::validate(&config)?;

    for (index, server) in config.servers.iter().enumerate() {
        server.register(index);
    }

    metrics::set(config.metrics.clone());
    let metrics = metrics::get();
    metrics.total_threads(budget.num_threads);
    for w in &registry.workers {
        metrics.total_workers(&w.name, w.num);
    }

    let mut php_ini = config.php_ini.clone();
    if !config.hot_reload.is_empty() && !php_ini.contains_key("opcache.revalidate_freq") {
        php_ini.insert("opcache.revalidate_freq".into(), "0".into());
    }

    let worker_threads: usize = registry.workers.iter().map(|w| w.num).sum();
    let server_shutdown_hooks = config
        .workers
        .iter()
        .filter_map(|w| w.on_server_shutdown.clone())
        .collect();

    let rt = Arc::new(Runtime {
        regular: REGULAR_POOL.clone(),
        regular_threads: Mutex::new(Vec::new()),
        workers: registry.workers,
        workers_by_name: registry.by_name,
        global_workers_by_path: registry.global_by_path,
        server_workers_by_path: registry.server_by_path,
        server_matchers: registry.server_matchers,
        max_requests: config.max_requests,
        max_wait: config.max_wait_time,
        max_idle: config
            .max_idle_time
            .filter(|d| !d.is_zero())
            .unwrap_or(DEFAULT_MAX_IDLE_TIME),
        num_threads: budget.num_threads,
        max_threads: AtomicUsize::new(budget.max_threads),
        max_threads_auto: budget.max_threads_auto,
        threads: RwLock::new(Vec::new()),
        watcher_enabled: AtomicBool::new(false),
        startup_failures: Mutex::new(Some(Vec::new())),
        accepting: AtomicBool::new(false),
        scaler: Mutex::new(None),
        server_shutdown_hooks,
        php_ini: Mutex::new(php_ini),
        hot_reload: !config.hot_reload.is_empty(),
        mercure_hub: config.mercure_hub.clone(),
    });

    // Thread 0 must exist before the main thread starts: the main thread
    // reports logs with index 0.
    *rt.threads.write() = vec![Arc::new(PhpThread::new(0))];
    *RUNTIME.write() = Some(rt.clone());

    if let Err(e) = start_main_thread(budget.num_threads) {
        *RUNTIME.write() = None;
        return Err(e);
    }

    let max_threads = rt.max_threads();
    *rt.threads.write() = (0..max_threads)
        .map(|i| Arc::new(PhpThread::new(i)))
        .collect();

    // SAFETY: allocates the C-side metrics array, freed in stop_runtime().
    unsafe { frankenphp_sys::frankenphp_init_thread_metrics(max_threads as i32) };
    crate::headers::init_common_keys();

    if let Err(e) = boot_threads(&rt, budget.num_threads - worker_threads) {
        stop_runtime(&rt);
        return Err(e);
    }

    let failures = rt.startup_failures.lock().take().unwrap_or_default();
    if let Some(error) = failures.into_iter().next() {
        stop_runtime(&rt);
        return Err(Error::Config(format!(
            "failed to initialize workers: {error}"
        )));
    }

    if let Err(e) = crate::watcher::start(&rt, &config) {
        stop_runtime(&rt);
        return Err(e);
    }

    if max_threads > budget.num_threads {
        *rt.scaler.lock() = Some(Scaler::start(rt.clone()));
    }

    rt.accepting.store(true, Ordering::Release);

    tracing::info!(
        php_version = %crate::php_version().version,
        total_threads = budget.num_threads,
        worker_threads,
        max_threads,
        max_requests = config.max_requests,
        "FrankenPHP started"
    );

    for hook in config
        .workers
        .iter()
        .filter_map(|w| w.on_server_startup.as_ref())
    {
        hook();
    }

    Ok(())
}

fn boot_threads(rt: &Arc<Runtime>, num_regular: usize) -> Result<(), Error> {
    let threads = rt.threads();
    let mut next = 0;

    for _ in 0..num_regular {
        threads[next].boot(rt, Handler::Regular)?;
        next += 1;
    }
    for worker in &rt.workers {
        for _ in 0..worker.num {
            threads[next].boot(rt, Handler::Worker(worker.clone()))?;
            next += 1;
        }
    }

    for thread in &threads[..next] {
        thread.wait_for(&[
            ThreadState::Ready,
            ThreadState::Inactive,
            ThreadState::ShuttingDown,
            ThreadState::Done,
        ]);
    }

    Ok(())
}

/// Stops every thread, then the main thread, and forgets the runtime.
fn stop_runtime(rt: &Arc<Runtime>) {
    // The hooks run first and may still send messages to the workers.
    for hook in &rt.server_shutdown_hooks {
        hook();
    }

    rt.accepting.store(false, Ordering::Release);
    for worker in &rt.workers {
        worker.stopped.store(true, Ordering::Release);
    }

    crate::watcher::stop();
    if let Some(scaler) = rt.scaler.lock().take() {
        scaler.stop();
    }

    let threads = rt.threads();
    let handles: Vec<_> = threads
        .iter()
        .filter(|t| t.state() != ThreadState::Reserved)
        .cloned()
        .map(|thread| {
            let rt = rt.clone();
            std::thread::spawn(move || {
                if thread.request_shutdown(&rt)
                    || !matches!(thread.state(), ThreadState::Done | ThreadState::Reserved)
                {
                    wait_for_exit(
                        &thread,
                        &[ThreadState::Done, ThreadState::Reserved],
                        SHUTDOWN_GRACE_PERIOD,
                    );
                }
            })
        })
        .collect();
    for handle in handles {
        let _ = handle.join();
    }

    stop_main_thread(MainPhase::Done);

    // SAFETY: every PHP thread has exited.
    unsafe { frankenphp_sys::frankenphp_destroy_thread_metrics() };

    *RUNTIME.write() = None;
    metrics::get().shutdown();
}

/// Waits for a thread to reach one of the states, arming force-kill after the grace period.
fn wait_for_exit(thread: &PhpThread, states: &[ThreadState], grace: Duration) {
    if thread.wait_for_timeout(states, grace).is_some() {
        return;
    }

    tracing::warn!(
        thread = thread.index,
        "thread did not stop in time, force-killing it"
    );
    thread.force_kill();
    // Never give up: freeing the runtime while a thread lives is a use-after-free.
    thread.wait_for(states);
}

/// Stops the request threads and PHP. Does nothing if the runtime is not running.
pub fn shutdown() {
    let _lifecycle = LIFECYCLE.lock();

    let Some(rt) = runtime() else {
        return;
    };

    stop_runtime(&rt);

    tracing::info!("FrankenPHP shut down");
}

pub fn is_running() -> bool {
    RUNTIME.read().as_ref().is_some_and(|rt| rt.is_accepting())
}

/// Set when a restart was requested while a lifecycle operation was running.
static RESTART_PENDING: AtomicBool = AtomicBool::new(false);

/// Restarts the workers as soon as possible, without blocking the caller.
/// Used by the file watcher: a restart requested during init, shutdown or
/// another restart is performed right after it.
pub(crate) fn schedule_restart() {
    RESTART_PENDING.store(true, Ordering::Release);
    std::thread::spawn(|| {
        while RESTART_PENDING.load(Ordering::Acquire) {
            let Some(_lifecycle) = LIFECYCLE.try_lock() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            RESTART_PENDING.store(false, Ordering::Release);
            match runtime() {
                Some(rt) if rt.is_accepting() => {
                    reboot_all_threads(&rt);
                }
                _ => return,
            }
        }
    });
}

/// Gracefully restarts every PHP thread and the PHP module itself, which also
/// resets opcache. Returns false if the runtime is not running or a
/// lifecycle operation is in progress.
pub fn restart_workers() -> bool {
    let Some(_lifecycle) = LIFECYCLE.try_lock() else {
        return false;
    };
    let Some(rt) = runtime() else {
        return false;
    };

    reboot_all_threads(&rt)
}

fn reboot_all_threads(rt: &Arc<Runtime>) -> bool {
    // No scaling while rebooting.
    let _scaling = SCALING.lock();
    let threads = rt.threads();

    // Stop every OS thread, keeping its handler.
    let rebooting: Vec<_> = threads
        .iter()
        .filter(|t| t.request_force_reboot(rt))
        .cloned()
        .collect();
    let handles: Vec<_> = rebooting
        .iter()
        .cloned()
        .map(|thread| {
            std::thread::spawn(move || {
                wait_for_exit(
                    &thread,
                    &[ThreadState::YieldingForReboot, ThreadState::Done],
                    REBOOT_GRACE_PERIOD,
                );
            })
        })
        .collect();
    for handle in handles {
        let _ = handle.join();
    }

    // Restart the PHP module (MSHUTDOWN/MINIT), which resets opcache.
    stop_main_thread(MainPhase::Rebooting);
    if let Err(e) = start_main_thread(rt.num_threads) {
        tracing::error!(error = %e, "failed to restart the main PHP thread");
        return false;
    }

    for thread in &rebooting {
        if thread.compare_and_swap(ThreadState::YieldingForReboot, ThreadState::RebootReady) {
            thread.restart_os_thread();
        }
    }
    for thread in &rebooting {
        thread.wait_for(&[
            ThreadState::Ready,
            ThreadState::Inactive,
            ThreadState::TransitionComplete,
            ThreadState::ShuttingDown,
            ThreadState::Done,
        ]);
    }

    true
}

/// Version of the linked PHP.
#[derive(Clone, Debug)]
pub struct PhpVersion {
    pub major: u8,
    pub minor: u8,
    pub release: u8,
    pub extra: String,
    pub version: String,
    pub version_id: u64,
}

pub fn php_version() -> PhpVersion {
    // SAFETY: returns static data.
    let v = unsafe { frankenphp_sys::frankenphp_get_version() };
    let to_string = |p: *const std::os::raw::c_char| {
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: static NUL-terminated strings from php_version.h.
            unsafe { std::ffi::CStr::from_ptr(p) }
                .to_string_lossy()
                .into_owned()
        }
    };

    PhpVersion {
        major: v.major_version,
        minor: v.minor_version,
        release: v.release_version,
        extra: to_string(v.extra_version),
        version: to_string(v.version),
        version_id: v.version_id as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(num: usize, max_threads: usize) -> WorkerConfig {
        WorkerConfig::new("worker.php")
            .num(num)
            .max_threads(max_threads)
    }

    #[test]
    fn defaults_to_twice_the_cpus() {
        let budget = calculate_max_threads(&Config::default(), 8).unwrap();
        assert_eq!((budget.num_threads, budget.max_threads), (8, 8));
    }

    #[test]
    fn workers_come_on_top_of_num_threads() {
        let config = Config {
            num_threads: Some(2),
            workers: vec![worker(3, 0)],
            ..Default::default()
        };
        let budget = calculate_max_threads(&config, 8).unwrap();
        assert_eq!((budget.num_threads, budget.max_threads), (5, 5));
    }

    #[test]
    fn worker_max_threads_raises_the_total() {
        let config = Config {
            workers: vec![worker(2, 5)],
            ..Default::default()
        };
        let budget = calculate_max_threads(&config, 8).unwrap();
        assert_eq!((budget.num_threads, budget.max_threads), (3, 6));
    }

    #[test]
    fn rejects_max_below_num() {
        let config = Config {
            num_threads: Some(4),
            max_threads: MaxThreads::Count(2),
            ..Default::default()
        };
        let err = calculate_max_threads(&config, 8).unwrap_err().to_string();
        assert!(
            err.contains("max_threads (2) must be greater than or equal to num_threads (4)"),
            "{err}"
        );
    }

    #[test]
    fn rejects_worker_max_below_num() {
        let config = Config {
            workers: vec![worker(4, 2)],
            ..Default::default()
        };
        assert!(calculate_max_threads(&config, 8).is_err());
    }

    /// Table of upstream TestCorrectThreadCalculation (max_procs = 8).
    #[test]
    fn correct_thread_calculation() {
        let w = |num, max| WorkerConfig::new("worker.php").num(num).max_threads(max);
        let cfg = |num: Option<usize>, max: MaxThreads, workers: Vec<WorkerConfig>| Config {
            num_threads: num,
            max_threads: max,
            workers,
            ..Default::default()
        };
        let ok = |config: Config, num: usize, max: usize| {
            let budget = calculate_max_threads(&config, 8).expect("valid configuration");
            assert_eq!((budget.num_threads, budget.max_threads), (num, max), "{config:?}");
        };
        let auto = |config: Config, num: usize| {
            let budget = calculate_max_threads(&config, 8).expect("valid configuration");
            assert_eq!(budget.num_threads, num, "{config:?}");
            assert!(budget.max_threads_auto);
        };
        let err = |config: Config| assert!(calculate_max_threads(&config, 8).is_err(), "{config:?}");
        let one = || vec![w(1, 0)];

        ok(cfg(None, MaxThreads::Unset, vec![]), 8, 8);
        ok(cfg(None, MaxThreads::Unset, one()), 8, 8);
        ok(cfg(Some(1), MaxThreads::Unset, vec![]), 1, 1);
        ok(cfg(Some(2), MaxThreads::Unset, one()), 3, 3);
        ok(cfg(Some(1), MaxThreads::Unset, one()), 2, 2);
        ok(cfg(Some(2), MaxThreads::Unset, vec![w(0, 0)]), 10, 10);
        ok(cfg(None, MaxThreads::Count(10), vec![]), 1, 10);
        ok(cfg(None, MaxThreads::Count(10), one()), 2, 10);
        ok(cfg(Some(5), MaxThreads::Count(10), one()), 6, 10);
        auto(cfg(None, MaxThreads::Auto, vec![]), 1);
        auto(cfg(None, MaxThreads::Auto, one()), 2);
        auto(cfg(Some(2), MaxThreads::Auto, vec![]), 2);
        auto(cfg(Some(2), MaxThreads::Auto, one()), 3);
        ok(cfg(None, MaxThreads::Unset, vec![w(1, 5)]), 2, 6);
        ok(cfg(None, MaxThreads::Unset, vec![w(1, 4), w(4, 4)]), 6, 9);
        ok(cfg(Some(10), MaxThreads::Unset, vec![w(1, 4), w(3, 4)]), 14, 18);
        ok(cfg(None, MaxThreads::Count(5), vec![w(1, 3)]), 2, 5);
        ok(cfg(None, MaxThreads::Count(5), vec![w(1, 4), w(1, 4)]), 3, 5);
        err(cfg(Some(1), MaxThreads::Count(1), one()));
        err(cfg(Some(2), MaxThreads::Count(1), vec![]));
        err(cfg(None, MaxThreads::Count(1), one()));
        err(cfg(None, MaxThreads::Count(5), vec![w(1, 10)]));
        err(cfg(None, MaxThreads::Unset, vec![w(3, 2)]));
    }

    #[test]
    fn worker_num_defaults_to_max_procs() {
        let config = Config {
            workers: vec![worker(0, 0)],
            ..Default::default()
        };
        let budget = calculate_max_threads(&config, 8).unwrap();
        assert_eq!(budget.worker_nums, vec![8]);
        assert_eq!(budget.num_threads, 9);
    }
}
