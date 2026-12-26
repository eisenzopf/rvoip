# Performance

These figures were measured on the published 0.5.0 release. Later releases have
not repeated the benchmark.

One AWS c8i.4xlarge (16 vCPU, 8 cores, Intel Xeon 6, 32 GiB) running a single
rvoip process, measured with the RFC 7501/7502 benchmark:

| Workload | Max CPS | CPS per vCPU | Concurrent calls (10 s calls) | p50 setup at 90% load | p99 setup at 90% load |
| --- | ---: | ---: | ---: | ---: | ---: |
| SIP over TLS, signaling only | 8,348 | ~520 | n/a | 1 ms | 6 ms |
| SIP over UDP, signaling only | 8,256 | ~515 | n/a | 1 ms | 6 ms |
| TLS + SRTP (SDES), G.711, 10 s calls | 1,124 | ~70 | ~11,200 | 1 ms | 4 ms |
| UDP + RTP, G.711, 10 s calls | 1,204 | ~75 | ~12,000 | n/m | n/m |

At 2x capacity, rvoip keeps admitting calls at its max CPS, refuses the
excess with fast 503 responses, and recovers cleanly once the load drops.

- Max CPS (calls per second; RFC 7502's Session Establishment Rate) is the
  highest rate with zero failed calls over a trial of at least 180 s and
  50,000 call attempts.
- rvoip was measured as a terminating endpoint: it answers each call and echoes
  its media. A relaying B2BUA or SBC handles two call legs per session.
- G.711 media is passed through; nothing is transcoded.
- Concurrent calls is the CPS times the 10 s call length, not a measured
  maximum; long-call capacity, where most SBC datasheets quote their
  concurrency, has not been measured yet.
- The server is a cloud VM, not an appliance.
- p50 and p99 setup are the RFC 6076 session request delay measured at 90% of
  max CPS, recorded in whole milliseconds (so 1 ms means 1 ms or less);
  n/m = not measured.
- The UDP + RTP max CPS was confirmed twice rather than three times.
- The release check also passed at 5% above the TLS and UDP signaling max CPS,
  so those two figures may be slightly understated.
- Not yet measured: B2BUA/relay mode (two legs per call), registrations,
  transcoding, WebRTC (DTLS-SRTP), and failover.

Full method and per-trial data: [RFC 7501/7502 benchmark report](../crates/sip/rvoip-sip/docs/releases/qualification/20261124T012650Z-45304004340/rfc7502-ietf-report.md).
