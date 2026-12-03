//! Opt-in measurements for the SIP policy acceptance baseline.

use rvoip_sip::Config;
use serde_json::{json, Value};

#[cfg(feature = "sip-policy")]
mod telemetry {
    use rvoip_sip::policy::telemetry::{
        SamplingRate, TelemetryConfig, TelemetryReceiver, TelemetryScope, TelemetrySink,
    };
    use rvoip_sip::policy::{
        baseline, Mode, PolicyEngine, PolicyPack, RateLimit, RateLimiter, RateLimiterConfig, Rule,
        RuleCondition, RuleScope, Stage,
    };
    use rvoip_sip::{Config, IngressPolicy, IngressPolicyStats};
    use serde_json::{json, Value};
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const LISTENER: &str = "benchmark-sip-telemetry";
    static INSTALLED: OnceLock<IngressPolicy> = OnceLock::new();
    static SATURATED: OnceLock<Saturated> = OnceLock::new();

    struct Saturated {
        sink: TelemetrySink,
        scope: TelemetryScope,
        engine: Arc<PolicyEngine>,
        _receiver: Mutex<TelemetryReceiver>,
    }

    pub(super) fn configure_installed(config: Config) -> Config {
        let policy = INSTALLED.get_or_init(|| {
            IngressPolicy::new(
                Arc::new(baseline::scanner_observation(1, LISTENER).unwrap()),
                LISTENER,
            )
        });
        config.with_sip_ingress_policy(policy.clone())
    }

    pub(super) fn installed_stats() -> Option<IngressPolicyStats> {
        INSTALLED.get().map(IngressPolicy::stats)
    }

    pub(super) fn configure(config: Config) -> Config {
        let saturated = SATURATED.get_or_init(|| {
            let config = TelemetryConfig::new(1, SamplingRate::new(1, 1).unwrap())
                .unwrap()
                .with_key(1, rand::random());
            let (sink, receiver) = TelemetrySink::channel(config);
            let scope = sink.tenant_scope(1, "benchmark-tenant").unwrap();
            Saturated {
                sink,
                scope,
                engine: Arc::new(baseline::scanner_observation(1, LISTENER).unwrap()),
                _receiver: Mutex::new(receiver),
            }
        });
        config.with_sip_ingress_policy(
            IngressPolicy::new(Arc::clone(&saturated.engine), LISTENER)
                .with_telemetry(saturated.scope.clone()),
        )
    }

    pub(super) struct Stress {
        stop: mpsc::Sender<()>,
        worker: JoinHandle<Value>,
    }

    impl Stress {
        pub(super) fn start() -> Option<Self> {
            if !super::enabled("RVOIP_PERF_SIP_POLICY_QUALIFICATION_STRESS") {
                return None;
            }
            let engine = Arc::clone(
                &SATURATED
                    .get()
                    .expect("qualification stress requires saturated telemetry")
                    .engine,
            );
            let (stop, halt) = mpsc::channel();
            let worker = thread::spawn(move || {
                let second = Duration::from_secs(1);
                let rate = RateLimiterConfig::new(
                    RateLimit::new(1_000, second, 32).unwrap(),
                    RateLimit::new(10, second, 1).unwrap(),
                    64,
                    2 * second,
                )
                .unwrap();
                let sources = RateLimiter::new(rate, Instant::now);
                let rule = Rule::new(
                    "benchmark.fixture",
                    Stage::Ingress,
                    RuleCondition::UserAgentProduct {
                        product: "BenchmarkFixtureDiscardOnly".to_owned(),
                        version: None,
                    },
                )
                .with_scope(RuleScope::Listener {
                    listener_id: LISTENER.to_owned(),
                });
                let mut published = 0;
                let mut reload_errors = 0;
                let mut attempts = 0;
                let mut peak_tracked_sources = 0;
                let mut revision = 2;
                loop {
                    if engine
                        .reload(PolicyPack::single(revision, rule.clone()), Mode::Observe)
                        .is_ok()
                    {
                        published += 1;
                    } else {
                        reload_errors += 1;
                    }
                    revision += 1;
                    // Exercise a local budget table using synthetic metadata.
                    // SIP sockets only send the ordinary loopback workload.
                    for _ in 0..8 {
                        let octet = (attempts % 254 + 1) as u8;
                        let _ = sources.check_source(IpAddr::V4(Ipv4Addr::new(192, 0, 2, octet)));
                        attempts += 1;
                    }
                    peak_tracked_sources = peak_tracked_sources.max(sources.stats().tracked_keys);
                    if !matches!(
                        halt.recv_timeout(Duration::from_millis(50)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
                json!({
                    "successful_reloads": published,
                    "reload_errors": reload_errors,
                    "source_attempts": attempts,
                    "peak_tracked_sources": peak_tracked_sources,
                    "source_saturation_count": sources.stats().saturation_count,
                })
            });
            Some(Self { stop, worker })
        }

        pub(super) fn finish(self) -> Value {
            self.stop
                .send(())
                .expect("qualification worker still running");
            self.worker.join().expect("qualification worker completed")
        }
    }

    pub(super) fn snapshot() -> Option<Value> {
        let stats = SATURATED.get()?.sink.stats();
        Some(json!({
            "offered": stats.offered,
            "sampled": stats.sampled,
            "enqueued": stats.enqueued,
            "dropped_full": stats.dropped_full,
            "dropped_disconnected": stats.dropped_disconnected,
        }))
    }
}

#[cfg(feature = "perf-system-allocator")]
mod allocation {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering};

    static EVENTS: AtomicU64 = AtomicU64::new(0);

    #[global_allocator]
    static ALLOCATOR: CountingSystem = CountingSystem;

    struct CountingSystem;

    fn record(pointer: *mut u8) -> *mut u8 {
        if !pointer.is_null() {
            EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        pointer
    }

    // SAFETY: All operations preserve System's allocation contract, including
    // forwarding the original pointer and layouts without modification.
    unsafe impl GlobalAlloc for CountingSystem {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(unsafe { System.alloc(layout) })
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record(unsafe { System.alloc_zeroed(layout) })
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(unsafe { System.realloc(pointer, layout, size) })
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            unsafe { System.dealloc(pointer, layout) }
        }
    }

    pub(super) fn total() -> u64 {
        EVENTS.load(Ordering::Relaxed)
    }
}

fn allocation_count() -> Option<u64> {
    if !enabled("RVOIP_PERF_SIP_POLICY_COUNT_ALLOCATIONS") {
        return None;
    }
    #[cfg(feature = "perf-system-allocator")]
    return Some(allocation::total());
    #[cfg(not(feature = "perf-system-allocator"))]
    panic!("allocation counting requires the perf-system-allocator build feature");
}

fn enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value == "1")
}

pub fn selected() -> bool {
    enabled("RVOIP_PERF_SIP_POLICY_BASELINE")
}

fn installed_policy_selected() -> bool {
    enabled("RVOIP_PERF_SIP_POLICY_INSTALLED")
}

pub fn configure(mut config: Config) -> Config {
    if selected() {
        config.sip_transaction_dispatch_workers = Some(2);
        config.sip_transaction_dispatch_queue_capacity = Some(256);
    }
    if installed_policy_selected() {
        #[cfg(feature = "sip-policy")]
        {
            config = telemetry::configure_installed(config);
        }
        #[cfg(not(feature = "sip-policy"))]
        panic!("the installed policy workload requires the sip-policy build feature");
    }
    if enabled("RVOIP_PERF_SIP_POLICY_TELEMETRY_SATURATED") {
        #[cfg(feature = "sip-policy")]
        {
            config = telemetry::configure(config);
        }
        #[cfg(not(feature = "sip-policy"))]
        panic!("the saturated telemetry workload requires the sip-policy build feature");
    }
    if enabled("RVOIP_PERF_SIP_POLICY_DIAGNOSTICS") {
        config
            .with_sip_transaction_timing_diagnostics(true)
            .with_sip_udp_diagnostics(true)
    } else {
        config
    }
}

pub struct Point {
    allocations_at_start: Option<u64>,
    #[cfg(feature = "sip-policy")]
    installed_at_start: Option<rvoip_sip::IngressPolicyStats>,
    #[cfg(feature = "sip-policy")]
    stress: Option<telemetry::Stress>,
}

impl Point {
    pub fn begin() -> Option<Self> {
        let diagnostics = enabled("RVOIP_PERF_SIP_POLICY_DIAGNOSTICS");
        if !diagnostics && !installed_policy_selected() {
            return None;
        }
        if diagnostics {
            rvoip_sip_dialog::diagnostics::reset();
            rvoip_sip_transport::diagnostics::reset();
        }
        Some(Self {
            allocations_at_start: allocation_count(),
            #[cfg(feature = "sip-policy")]
            installed_at_start: telemetry::installed_stats(),
            #[cfg(feature = "sip-policy")]
            stress: telemetry::Stress::start(),
        })
    }

    pub fn finish(self) -> Value {
        #[cfg(feature = "sip-policy")]
        let qualification_stress = self.stress.map(telemetry::Stress::finish);
        #[cfg(not(feature = "sip-policy"))]
        let qualification_stress: Option<Value> = None;
        let allocations = self
            .allocations_at_start
            .zip(allocation_count())
            .map(|(start, end)| end.wrapping_sub(start));
        let sip = rvoip_sip_dialog::diagnostics::snapshot();
        let transport = rvoip_sip_transport::diagnostics::snapshot();
        let queue_samples = sip.transaction_dispatch_queue.count;
        #[cfg(feature = "sip-policy")]
        let telemetry = telemetry::snapshot();
        #[cfg(not(feature = "sip-policy"))]
        let telemetry: Option<Value> = None;
        #[cfg(feature = "sip-policy")]
        let installed_policy = self
            .installed_at_start
            .zip(telemetry::installed_stats())
            .map(|(start, end)| {
                json!({
                    "evaluated": end.evaluated.wrapping_sub(start.evaluated),
                    "discarded": end.discarded.wrapping_sub(start.discarded),
                    "would_discard": end.would_discard.wrapping_sub(start.would_discard),
                })
            });
        #[cfg(not(feature = "sip-policy"))]
        let installed_policy: Option<Value> = None;
        json!({
            "installed_policy": installed_policy,
            "saturated_telemetry": telemetry,
            "qualification_stress": qualification_stress,
            "transaction_dispatch_queue_depth_max": (queue_samples > 0)
                .then_some(sip.transaction_dispatch_queue_depth_max),
            "transaction_dispatch_queue_samples": queue_samples,
            "transaction_dispatch_backpressure_samples": sip.transaction_dispatch_backpressure.count,
            "udp_worker_queue_full": transport.udp_worker_queue_full,
            "allocation_total_blocks": allocations,
            "allocation_counter_kind": allocations.map(|_| "rust-system"),
        })
    }
}
