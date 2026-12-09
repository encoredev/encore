//! Process metrics: the CPU time (`encore.process.cpu.time`) and memory
//! (`encore.process.memory.usage`) of the processes a supervisor runs, each
//! observed at every collection under its own resource, in the
//! `encore.runtime` instrumentation scope.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use opentelemetry::metrics::MeterProvider as _;
use opentelemetry::{InstrumentationScope, KeyValue};

use super::aggregate::PrecomputedSum;
use super::{Aggregator, MeterProvider};
use crate::semconv::value::encore_cpu_mode;
use crate::semconv::{attr, metric};

/// The instrumentation scope of process metrics.
pub const SCOPE_NAME: &str = crate::scope::RUNTIME;

/// Starts meter providers given their process name and optional launch id.
type NewProvider = dyn Fn(&str, Option<&str>) -> MeterProvider + Send + Sync;

/// Observes processes, each in its own meter provider.
pub struct ProcessMetrics {
    new_provider: Box<NewProvider>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    processes: HashMap<String, Observed>,
    retiring: Vec<tokio::task::JoinHandle<()>>,
    held: bool,
}

/// A process's meter provider, and what it observes.
struct Observed {
    provider: MeterProvider,
    process: Arc<Process>,
}

/// A process as observed: its pid, 0 while it does not run, and once held,
/// its pid and usage when held.
#[derive(Default)]
struct Process {
    pid: AtomicU32,
    held: OnceLock<Option<(u32, encore_os::process::Usage)>>,
}

impl Process {
    /// Its pid and what it has used: as held, else as it runs now.
    fn read(&self) -> Option<(u32, encore_os::process::Usage)> {
        if let Some(held) = self.held.get() {
            return *held;
        }
        let pid = self.pid.load(Ordering::Relaxed);
        usage(pid).map(|u| (pid, u))
    }
}

impl ProcessMetrics {
    /// Observes each process in a meter provider `new_provider` starts for
    /// the process's name.
    pub fn new(new_provider: impl Fn(&str) -> MeterProvider + Send + Sync + 'static) -> Self {
        Self::with_factory(move |name, _| new_provider(name))
    }

    /// Observes each launch separately. `new_provider` receives the process
    /// name and `service.instance.id` for its resource.
    pub fn new_for_instances(
        new_provider: impl Fn(&str, &str) -> MeterProvider + Send + Sync + 'static,
    ) -> Self {
        Self::with_factory(move |name, id| new_provider(name, id.expect("launch id")))
    }

    fn with_factory(
        new_provider: impl Fn(&str, Option<&str>) -> MeterProvider + Send + Sync + 'static,
    ) -> Self {
        Self {
            new_provider: Box::new(new_provider),
            state: Mutex::default(),
        }
    }

    /// Observes `name`'s process as `pid` from now on; none observes nothing
    /// until it runs again. Its meter provider starts when it first runs. A
    /// new pid starts its CPU time over. Use with [`Self::new`].
    pub fn set(&self, name: &str, pid: Option<u32>) {
        let mut state = self.state.lock().expect("processes lock poisoned");
        let pid = pid.unwrap_or(0);
        match state.processes.get(name) {
            Some(observed) => observed.process.pid.store(pid, Ordering::Relaxed),
            None if pid == 0 => {}
            None => {
                state
                    .processes
                    .insert(name.to_string(), self.start(name, pid, None));
            }
        }
    }

    /// Updates the complete snapshot of `(process name, pid, launch id)` tuples.
    /// Use with [`Self::new_for_instances`] in a Tokio runtime. A retired launch
    /// stops observing its PID and shuts down without blocking the next launch.
    pub fn set_instances<'a>(&self, processes: impl IntoIterator<Item = (&'a str, u32, &'a str)>) {
        let mut state = self.state.lock().expect("processes lock poisoned");
        if state.held {
            return;
        }
        let mut live = HashSet::new();
        for (name, pid, id) in processes {
            live.insert(id);
            if !state.processes.contains_key(id) {
                state
                    .processes
                    .insert(id.to_owned(), self.start(name, pid, Some(id)));
            }
        }
        let State {
            processes,
            retiring,
            ..
        } = &mut *state;
        retiring.retain(|task| !task.is_finished());
        processes.retain(|id, observed| {
            if live.contains(id.as_str()) {
                return true;
            }
            observed.process.pid.store(0, Ordering::Relaxed);
            let provider = observed.provider.clone();
            retiring.push(tokio::spawn(async move { provider.shutdown().await }));
            false
        });
    }

    fn start(&self, name: &str, pid: u32, id: Option<&str>) -> Observed {
        let provider = (self.new_provider)(name, id);
        let process = Arc::new(Process {
            pid: AtomicU32::new(pid),
            ..Default::default()
        });
        observe(&provider, &process);
        Observed { provider, process }
    }

    /// Reads every process's usage now, and observes that from then on: the
    /// collections after, the last one too, see the processes as they were
    /// before they stop.
    pub fn hold(&self) {
        let mut state = self.state.lock().expect("processes lock poisoned");
        state.held = true;
        for observed in state.processes.values() {
            let process = &observed.process;
            let pid = process.pid.load(Ordering::Relaxed);
            _ = process.held.set(usage(pid).map(|u| (pid, u)));
        }
    }

    /// Collects and exports every process's metrics once more, and stops.
    pub async fn shutdown(&self) {
        let (providers, retiring) = {
            let mut state = self.state.lock().expect("processes lock poisoned");
            state.held = true;
            let providers = state
                .processes
                .drain()
                .map(|(_, o)| o.provider)
                .collect::<Vec<_>>();
            (providers, std::mem::take(&mut state.retiring))
        };
        for provider in providers {
            provider.shutdown().await;
        }
        for task in retiring {
            let _ = task.await;
        }
    }
}

/// Registers the instruments observing `process` in `provider`.
fn observe(provider: &MeterProvider, process: &Arc<Process>) {
    let scope = || {
        InstrumentationScope::builder(SCOPE_NAME)
            .with_version(env!("CARGO_PKG_VERSION"))
            .build()
    };
    let meter = provider.meter_with_scope(scope());
    let cpu = Arc::clone(process);
    // The pid last observed.
    let last = AtomicU32::new(0);
    // The CPU time's aggregator, once registered.
    let restarts = Arc::new(OnceLock::<Arc<Aggregator<PrecomputedSum<f64>>>>::new());
    let restart = Arc::clone(&restarts);
    meter
        .f64_observable_counter(metric::ENCORE_PROCESS_CPU_TIME)
        .with_unit("s")
        .with_description("CPU time a process has used.")
        .with_callback(move |observer| {
            let Some((pid, usage)) = cpu.read() else {
                return;
            };
            let previous = last.swap(pid, Ordering::Relaxed);
            for (mode, time) in [
                (encore_cpu_mode::USER, usage.user),
                (encore_cpu_mode::SYSTEM, usage.system),
            ] {
                let mode = [KeyValue::new(attr::ENCORE_CPU_MODE, mode)];
                if let Some(cpu) = restart.get().filter(|_| previous != 0 && previous != pid) {
                    cpu.restart(&mode);
                }
                observer.observe(time.as_secs_f64(), &mode);
            }
        })
        .build();
    if let Some(cpu) = provider.f64_observable_counter(scope(), metric::ENCORE_PROCESS_CPU_TIME) {
        _ = restarts.set(cpu);
    }
    let memory = Arc::clone(process);
    meter
        .i64_observable_up_down_counter(metric::ENCORE_PROCESS_MEMORY_USAGE)
        .with_unit("By")
        .with_description("The resident set size of a process.")
        .with_callback(move |observer| {
            if let Some((_, usage)) = memory.read() {
                observer.observe(i64::try_from(usage.rss).unwrap_or(i64::MAX), &[]);
            }
        })
        .build();
}

/// What the process `pid` has used, if it runs (0: none does) and can be
/// read.
fn usage(pid: u32) -> Option<encore_os::process::Usage> {
    if pid == 0 {
        return None;
    }
    encore_os::process::usage(pid).ok()
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::metrics::{Data, NumberValue};
    use crate::testing::{find_metric, point_attrs, sum_points};

    /// Records in memory, collecting by name.
    fn recording() -> (ProcessMetrics, Arc<Mutex<BTreeMap<String, MeterProvider>>>) {
        let providers = Arc::new(Mutex::new(BTreeMap::new()));
        let into = Arc::clone(&providers);
        let metrics = ProcessMetrics::new(move |name| {
            let provider = MeterProvider::new();
            into.lock()
                .unwrap()
                .insert(name.to_string(), provider.clone());
            provider
        });
        (metrics, providers)
    }

    #[test]
    fn a_running_process_has_its_cpu_time_and_memory_observed() {
        let (metrics, providers) = recording();
        metrics.set("users", Some(std::process::id()));
        metrics.set("billing", None);

        let providers = providers.lock().unwrap();
        assert_eq!(providers.keys().collect::<Vec<_>>(), ["users"]);
        let scopes = providers["users"].collect();

        let (scope, cpu) = find_metric(&scopes, metric::ENCORE_PROCESS_CPU_TIME);
        assert_eq!(scope, SCOPE_NAME);
        assert_eq!(cpu.unit, "s");
        assert!(matches!(
            cpu.data,
            Data::Sum {
                monotonic: true,
                ..
            }
        ));
        let modes: Vec<_> = sum_points(cpu)
            .iter()
            .map(|p| point_attrs(p)[attr::ENCORE_CPU_MODE].clone())
            .collect();
        assert_eq!(modes.len(), 2);
        assert!(modes.contains(&"user".to_string()), "{modes:?}");
        assert!(modes.contains(&"system".to_string()), "{modes:?}");

        let (_, memory) = find_metric(&scopes, metric::ENCORE_PROCESS_MEMORY_USAGE);
        assert_eq!(memory.unit, "By");
        assert!(matches!(
            memory.data,
            Data::Sum {
                monotonic: false,
                ..
            }
        ));
        let [point] = sum_points(memory) else {
            panic!("{memory:?}")
        };
        assert!(point.attributes.is_empty());
        assert!(
            matches!(point.value, NumberValue::I64(rss) if rss > 0),
            "{point:?}"
        );
    }

    #[test]
    fn a_new_pid_starts_the_cpu_time_over() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let (metrics, providers) = recording();
        metrics.set("users", Some(child.id()));
        let provider = providers.lock().unwrap()["users"].clone();
        let mut converter = crate::metrics::Converter::new(Default::default());
        let mut points = || {
            let scopes = converter.convert(provider.collect());
            let (_, cpu) = find_metric(&scopes, metric::ENCORE_PROCESS_CPU_TIME);
            sum_points(cpu).to_vec()
        };
        let before = points();
        // A process with more CPU time than the one before.
        metrics.set("users", Some(std::process::id()));
        let after = points();
        _ = child.kill();
        _ = child.wait();
        assert_eq!(after.len(), 2);
        for p in &after {
            assert!(p.start > before[0].time, "{p:?}");
        }
    }

    #[tokio::test]
    async fn a_restart_gets_a_new_provider_and_retires_the_old_one() {
        let providers = Arc::new(Mutex::new(BTreeMap::new()));
        let into = Arc::clone(&providers);
        let metrics = ProcessMetrics::new_for_instances(move |name, id| {
            assert_eq!(name, "users");
            let provider = MeterProvider::new();
            let previous = into.lock().unwrap().insert(id.to_owned(), provider.clone());
            assert!(previous.is_none());
            provider
        });
        // Identity, not PID, distinguishes a restart (the OS can reuse a PID).
        let pid = std::process::id();
        metrics.set_instances([("users", pid, "launch-a")]);
        metrics.set_instances([("users", pid, "launch-a")]);
        let old = providers.lock().unwrap()["launch-a"].clone();
        assert!(!old.collect().is_empty());
        metrics.set_instances([("users", pid, "launch-b")]);
        let new = providers.lock().unwrap()["launch-b"].clone();
        assert!(old.collect().iter().all(|s| s.metrics.is_empty()));
        assert!(!new.collect().is_empty());
        metrics.hold();
        metrics.set_instances([]);
        assert!(!new.collect().is_empty());
        metrics.shutdown().await;
    }

    #[test]
    fn a_held_process_is_observed_after_it_stops() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let (metrics, providers) = recording();
        metrics.set("users", Some(child.id()));
        metrics.hold();
        _ = child.kill();
        _ = child.wait();
        metrics.set("users", None);
        let scopes = providers.lock().unwrap()["users"].collect();
        let (_, cpu) = find_metric(&scopes, metric::ENCORE_PROCESS_CPU_TIME);
        assert_eq!(sum_points(cpu).len(), 2);
        let (_, memory) = find_metric(&scopes, metric::ENCORE_PROCESS_MEMORY_USAGE);
        assert_eq!(sum_points(memory).len(), 1);
    }

    #[test]
    fn a_stopped_process_is_not_observed() {
        let (metrics, providers) = recording();
        metrics.set("users", Some(std::process::id()));
        metrics.set("users", None);
        let scopes = providers.lock().unwrap()["users"].collect();
        assert!(scopes.iter().all(|s| s.metrics.is_empty()), "{scopes:?}");
    }
}
