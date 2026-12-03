//! Local release workload for two configured Edge proxy instances.

#[cfg(not(unix))]
fn main() {
    eprintln!("policy-edge-load requires a Unix loopback host");
    std::process::exit(2);
}

#[cfg(unix)]
mod unix {
    use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
    use rvoip_sip_core::{parse_message, Message, Method, Request, StatusCode};
    use rvoip_sip_policy::Mode;
    use serde_json::json;
    use sip_policy_examples::edge::{EdgeConfig, EdgeNode, PUBLIC_URI};
    use std::collections::HashMap;
    use std::error::Error;
    use std::io;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::UdpSocket;
    use tokio::sync::Notify;
    use tokio::task::JoinSet;
    use tokio::time::{sleep_until, timeout, Instant};

    type BenchResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
    const LOOPBACK: &str = "127.0.0.1:0";
    const SDP: &str = concat!(
        "v=0\r\n",
        "o=- 0 0 IN IP4 127.0.0.1\r\n",
        "s=Edge staging\r\n",
        "c=IN IP4 127.0.0.1\r\n",
        "t=0 0\r\n",
        "m=audio 4000 RTP/AVP 0\r\n",
    );
    const PEER_TAG: &str = "stage-peer";
    const COUNT: usize = 900;
    const ACTIVE: Duration = Duration::from_secs(10);
    const FINISH: Duration = Duration::from_secs(12);
    const FINAL_TIMEOUT: Duration = Duration::from_secs(5);

    #[cfg(feature = "edge-system-allocator")]
    mod allocator {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::sync::atomic::{AtomicU64, Ordering};

        struct CountingSystem;
        static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
        #[global_allocator]
        static ALLOCATOR: CountingSystem = CountingSystem;

        fn count(pointer: *mut u8) -> *mut u8 {
            if !pointer.is_null() {
                ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            }
            pointer
        }

        // SAFETY: System handles every operation using the original pointer
        // and layout. The extra operation only counts successful calls.
        unsafe impl GlobalAlloc for CountingSystem {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                count(unsafe { System.alloc(layout) })
            }

            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                count(unsafe { System.alloc_zeroed(layout) })
            }

            unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
                count(unsafe { System.realloc(pointer, layout, size) })
            }

            unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
                unsafe { System.dealloc(pointer, layout) }
            }
        }

        pub fn snapshot() -> u64 {
            ALLOCATIONS.load(Ordering::Relaxed)
        }
    }

    fn allocation_count() -> Option<u64> {
        #[cfg(feature = "edge-system-allocator")]
        return Some(allocator::snapshot());
        #[cfg(not(feature = "edge-system-allocator"))]
        None
    }

    fn process_cpu_seconds() -> io::Result<f64> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: getrusage initializes the supplied writable structure on success.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let usage = unsafe { usage.assume_init() };
        let seconds = |value: libc::timeval| value.tv_sec as f64 + value.tv_usec as f64 / 1e6;
        Ok(seconds(usage.ru_utime) + seconds(usage.ru_stime))
    }

    fn wire_request(source: SocketAddr, call_id: &str, method: Method) -> BenchResult<Vec<u8>> {
        let contact = format!("sip:staging-caller@{source}");
        let sequence = if method == Method::Bye { 2 } else { 1 };
        let (local_id, _) = call_id.split_once('@').ok_or("invalid staged Call-ID")?;
        let branch = format!("z9hG4bK-edge-{local_id}-{sequence}-{method}");
        let tag = (method != Method::Invite).then_some(PEER_TAG);
        let mut builder = SimpleRequestBuilder::new(method.clone(), PUBLIC_URI)?
            .from("Staged caller", &contact, Some("edge-load-client"))
            .to("Published route", PUBLIC_URI, tag)
            .contact(&contact, None)
            .call_id(call_id)
            .cseq(sequence)
            .via_socket_addr(source, "UDP", Some(&branch))
            .max_forwards(70);
        if method == Method::Invite {
            builder = builder.content_type("application/sdp").body(SDP);
        }
        Ok(Message::Request(builder.build()).to_bytes())
    }

    async fn expect_final(socket: &UdpSocket, call_id: &str, method: Method) -> BenchResult<()> {
        let mut buffer = [0; 4096];
        timeout(FINAL_TIMEOUT, async {
            loop {
                let len = socket.recv(&mut buffer).await?;
                let Message::Response(response) = parse_message(&buffer[..len])? else {
                    return Err("caller received a request".into());
                };
                if response.call_id().is_none_or(|id| id.as_str() != call_id)
                    || response.cseq().is_none_or(|seq| seq.method() != &method)
                    || response.status_code() < 200
                {
                    continue;
                }
                if response.status() != StatusCode::Ok {
                    return Err(format!("{method} received {}", response.status()).into());
                }
                return Ok(());
            }
        })
        .await
        .map_err(|_| format!("{call_id} timed out waiting for the {method} final response"))?
    }

    async fn call(id: usize, proxy: SocketAddr, ack_observed: Arc<[Notify]>) -> BenchResult<u64> {
        let socket = UdpSocket::bind(LOOPBACK).await?;
        socket.connect(proxy).await?;
        let call_id = format!("stage-{id}@example.invalid");
        let source = socket.local_addr()?;
        let started = Instant::now();
        socket
            .send(&wire_request(source, &call_id, Method::Invite)?)
            .await?;
        expect_final(&socket, &call_id, Method::Invite).await?;
        let latency = started.elapsed().as_nanos() as u64;
        socket
            .send(&wire_request(source, &call_id, Method::Ack)?)
            .await?;
        timeout(FINAL_TIMEOUT, ack_observed[id].notified())
            .await
            .map_err(|_| format!("{call_id} ACK did not reach the backend"))?;
        socket
            .send(&wire_request(source, &call_id, Method::Bye)?)
            .await?;
        expect_final(&socket, &call_id, Method::Bye).await?;
        Ok(latency)
    }

    fn success_response(request: &Request) -> Vec<u8> {
        let mut response = SimpleResponseBuilder::response_from_request(
            request,
            StatusCode::Ok,
            None,
        )
        .to("Published backend", PUBLIC_URI, Some(PEER_TAG));
        if request.method == Method::Invite {
            response = response
                .contact(PUBLIC_URI, None)
                .content_type("application/sdp")
                .body(SDP);
        }
        Message::Response(response.build()).to_bytes()
    }

    #[derive(Default)]
    struct BackendCounts {
        invites: usize,
        acks: usize,
        byes: usize,
    }

    async fn answer_calls(
        backend: UdpSocket,
        nodes: [SocketAddr; 2],
        ack_observed: Arc<[Notify]>,
    ) -> BenchResult<[BackendCounts; 2]> {
        let mut counts = std::array::from_fn::<_, 2, _>(|_| BackendCounts::default());
        let mut calls = HashMap::new();
        let mut buffer = [0; 4096];
        while counts.iter().map(|count| count.byes).sum::<usize>() < COUNT {
            let (len, peer) = backend.recv_from(&mut buffer).await?;
            let index = nodes
                .iter()
                .position(|addr| *addr == peer)
                .ok_or("unknown backend peer")?;
            let Message::Request(request) = parse_message(&buffer[..len])? else {
                return Err("backend received a response".into());
            };
            if request.uri().to_string() != PUBLIC_URI {
                return Err("unexpected or unauthorized backend destination".into());
            }
            let call_id = request
                .call_id()
                .and_then(|id| id.as_str().strip_prefix("stage-"))
                .and_then(|id| id.strip_suffix("@example.invalid"))
                .and_then(|id| id.parse::<usize>().ok())
                .filter(|id| *id < COUNT && *id % 2 == index)
                .ok_or("unexpected Call-ID on backend lane")?;
            match request.method {
                Method::Invite => {
                    if calls.insert(call_id, false).is_some() {
                        return Err("duplicate INVITE in staged call".into());
                    }
                    counts[index].invites += 1;
                }
                Method::Ack => {
                    let acknowledged = calls.get_mut(&call_id).ok_or("ACK without INVITE")?;
                    if *acknowledged {
                        return Err("duplicate ACK in staged call".into());
                    }
                    *acknowledged = true;
                    counts[index].acks += 1;
                    ack_observed[call_id].notify_one();
                    continue;
                }
                Method::Bye => {
                    if calls.remove(&call_id) != Some(true) {
                        return Err("BYE without established staged call".into());
                    }
                    counts[index].byes += 1;
                }
                _ => return Err("unexpected staged call event".into()),
            }
            backend.send_to(&success_response(&request), peer).await?;
        }
        if !calls.is_empty() {
            return Err("staged backend retained active calls".into());
        }
        Ok(counts)
    }

    fn offset(id: usize) -> Duration {
        let n = (id + 1) as f64;
        let seconds = if id < 100 {
            (n / 25.0).sqrt()
        } else {
            2.0 + (n - 100.0) / 100.0
        };
        Duration::from_secs_f64(seconds)
    }

    fn percentile(sorted: &[u64], centile: usize) -> u64 {
        sorted[(sorted.len() * centile).div_ceil(100) - 1]
    }

    pub async fn run() -> BenchResult<()> {
        let backend = UdpSocket::bind(LOOPBACK).await?;
        let protected = UdpSocket::bind(LOOPBACK).await?;
        let public_backend = backend.local_addr()?;
        let protected_backend = protected.local_addr()?;
        let password = uuid::Uuid::new_v4().to_string();
        let config = || {
            let mut config = EdgeConfig::loopback(
                public_backend,
                protected_backend,
                "stage-fixture-trunk",
                password.as_str(),
            );
            config.telemetry_capacity = 1;
            config
        };
        let first = EdgeNode::start(config()).await?;
        let second = EdgeNode::start(config()).await?;
        first.reload_scanner(2, "EdgeStageScannerV2")?;
        first.set_scanner_mode(Mode::Enforce)?;
        let addresses = [first.public_addr(), second.public_addr()];
        let ack_observed: Arc<[Notify]> =
            (0..COUNT).map(|_| Notify::new()).collect::<Vec<_>>().into();
        let backend_acks = Arc::clone(&ack_observed);
        let backend_task = tokio::spawn(async move {
            let result = answer_calls(backend, addresses, backend_acks).await;
            if let Err(error) = &result {
                eprintln!("staged backend: {error}");
            }
            result
        });
        rvoip_sip_dialog::diagnostics::set_enabled(true);
        rvoip_sip_dialog::diagnostics::set_transaction_timing_enabled(true);
        rvoip_sip_transport::diagnostics::set_enabled(true);
        rvoip_sip_dialog::diagnostics::reset();
        rvoip_sip_transport::diagnostics::reset();

        let mut latencies = Vec::with_capacity(COUNT);
        let mut calls = JoinSet::new();
        let started = Instant::now();
        let cpu = process_cpu_seconds()?;
        let allocation_start = allocation_count();
        for id in 0..COUNT {
            sleep_until(started + offset(id)).await;
            while let Some(result) = calls.try_join_next() {
                latencies.push(result??);
            }
            calls.spawn(call(id, addresses[id % 2], Arc::clone(&ack_observed)));
        }
        sleep_until(started + ACTIVE).await;
        let active_wall = started.elapsed().as_secs_f64();
        while let Some(result) = calls.join_next().await {
            latencies.push(result??);
        }
        let cpu_pct = (process_cpu_seconds()? - cpu) * 100.0 / started.elapsed().as_secs_f64();
        let allocations = allocation_count()
            .zip(allocation_start)
            .map(|(after, before)| after - before);
        let counts = timeout(FINAL_TIMEOUT, backend_task).await???;
        sleep_until(started + FINISH).await;

        let dialog = rvoip_sip_dialog::diagnostics::snapshot();
        let transport = rvoip_sip_transport::diagnostics::snapshot();
        let snapshots = [first.snapshot(), second.snapshot()];
        let mut unexpected = [0; 4096];
        let protected_arrivals = match protected.try_recv_from(&mut unexpected) {
            Ok(_) => 1,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => 0,
            Err(error) => return Err(error.into()),
        };
        let valid = latencies.len() == COUNT
            && protected_arrivals == 0
            && counts.iter().all(|count| {
                count.invites == COUNT / 2 && count.acks == COUNT / 2 && count.byes == COUNT / 2
            })
            && snapshots
                .iter()
                .zip([(2, Mode::Enforce), (1, Mode::Observe)])
                .all(|(snap, (revision, mode))| {
                    snap.scanner_revision == Some(revision)
                        && snap.scanner_mode == mode
                        && snap.route_revision == Some(1)
                        && snap.route_mode == Mode::Enforce
                        && snap.public_ingress.evaluated == (COUNT / 2 * 3) as u64
                        && snap.public_ingress.discarded == 0
                        && snap.public_ingress.would_discard == 0
                        && snap.public_telemetry.dropped_full > 0
                })
            && dialog.transaction_dispatch_queue.count > 0
            && dialog.transaction_dispatch_backpressure.count == 0
            && transport.udp_worker_queue_full == 0;
        latencies.sort_unstable();
        let setup_p50_ns = (!latencies.is_empty()).then(|| percentile(&latencies, 50));
        let setup_p99_ns = (!latencies.is_empty()).then(|| percentile(&latencies, 99));
        let nodes = snapshots
            .iter()
            .zip(counts)
            .map(|(snap, count)| {
                json!({
                    "scanner_revision": snap.scanner_revision,
                    "scanner_mode": snap.scanner_mode,
                    "route_revision": snap.route_revision,
                    "route_mode": snap.route_mode,
                    "ingress_evaluated": snap.public_ingress.evaluated,
                    "ingress_discarded": snap.public_ingress.discarded,
                    "ingress_would_discard": snap.public_ingress.would_discard,
                    "detail_dropped_full": snap.public_telemetry.dropped_full,
                    "backend_invites": count.invites,
                    "backend_acks": count.acks,
                    "backend_byes": count.byes,
                })
            })
            .collect::<Vec<_>>();
        println!(
            "{}",
            json!({
                "schema": "rvoip-sip-policy-edge-load-v1",
                "allocator": if allocations.is_some() { "system" } else { "mimalloc" },
                "calls_offered": COUNT,
                "calls_completed": latencies.len(),
                "active_dispatch_seconds": active_wall,
                "achieved_cps": latencies.len() as f64 / active_wall,
                "setup_p50_ns": setup_p50_ns,
                "setup_p99_ns": setup_p99_ns,
                "average_process_cpu_pct": cpu_pct,
                "transaction_dispatch_samples": dialog.transaction_dispatch_queue.count,
                "transaction_dispatch_depth_max": dialog.transaction_dispatch_queue_depth_max,
                "transaction_dispatch_backpressure": dialog.transaction_dispatch_backpressure.count,
                "udp_worker_queue_full": transport.udp_worker_queue_full,
                "allocation_total_blocks": allocations,
                "protected_backend_arrivals": protected_arrivals,
                "nodes": nodes,
                "valid": valid,
            })
        );
        first.stop().await;
        second.stop().await;
        if !valid {
            return Err("staged workload violated its SIP or queue oracle".into());
        }
        Ok(())
    }
}

#[cfg(unix)]
#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    unix::run().await
}
