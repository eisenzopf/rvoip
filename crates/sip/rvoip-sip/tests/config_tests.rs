//! Configuration Tests
//!
//! Tests Config constructors, defaults, and field values.

use rvoip_sip::{
    Config, DtlsSetupRole, MediaMode, MediaSessionControllerConfig, PerformanceConfig,
    RtpSessionBufferConfig, RtpTransportBufferConfig, SessionError, SipContactMode, SipNatConfig,
    SipRuntimeConfig, SipTlsMode, SrtpKeyingMode, SymmetricRtpLatchPolicy, SymmetricRtpPolicy,
};
#[cfg(feature = "dtls-srtp")]
use rvoip_sip_core::types::sdp::CryptoSuite;
use rvoip_sip_transport::UdpParseDispatch;
use std::net::{IpAddr, SocketAddr};

// ── Config::local ───────────────────────────────────────────────────────────

#[test]
fn test_config_local_ip() {
    let c = Config::local("alice", 5060);
    let localhost: IpAddr = "127.0.0.1".parse().unwrap();
    assert_eq!(c.local_ip, localhost);
}

#[test]
fn test_config_local_port() {
    let c = Config::local("alice", 5060);
    assert_eq!(c.sip_port, 5060);
    assert_eq!(c.bind_addr.port(), 5060);
}

#[test]
fn test_config_local_uri() {
    let c = Config::local("alice", 5060);
    assert_eq!(c.local_uri, "sip:alice@127.0.0.1:5060");
}

#[test]
fn test_config_local_media_ports() {
    let c = Config::local("alice", 5060);
    assert!(c.media_port_start < c.media_port_end);
    assert_eq!(c.media_port_start, Config::DEFAULT_MEDIA_PORT_START);
    assert_eq!(c.media_port_end, Config::DEFAULT_MEDIA_PORT_END);
}

#[test]
fn test_config_local_no_state_table_path() {
    let c = Config::local("alice", 5060);
    assert!(c.state_table_path.is_none());
}

// ── Config::on ──────────────────────────────────────────────────────────────

#[test]
fn test_config_on_custom_ip() {
    let ip: IpAddr = "192.168.1.50".parse().unwrap();
    let c = Config::on("bob", ip, 5080);
    assert_eq!(c.local_ip, ip);
    assert_eq!(c.sip_port, 5080);
    assert_eq!(c.bind_addr.ip(), ip);
    assert_eq!(c.bind_addr.port(), 5080);
}

#[test]
fn test_config_on_uri_includes_ip() {
    let ip: IpAddr = "10.0.0.1".parse().unwrap();
    let c = Config::on("charlie", ip, 5090);
    assert_eq!(c.local_uri, "sip:charlie@10.0.0.1:5090");
}

#[test]
fn test_config_on_ipv6() {
    let ip: IpAddr = "::1".parse().unwrap();
    let c = Config::on("ipv6user", ip, 5060);
    assert_eq!(c.local_ip, ip);
    // RFC 3261 §25.1 / RFC 5118 §4.1: an IPv6 host is an IPv6reference.
    assert_eq!(c.local_uri, "sip:ipv6user@[::1]:5060");
    let uri: rvoip_sip_core::Uri = c.local_uri.parse().expect("local_uri parses");
    assert_eq!(uri.host, rvoip_sip_core::Host::Address(ip));
    assert_eq!(uri.port, Some(5060));
    c.validate().expect("single-family IPv6 config is valid");
}

/// A named change to an otherwise valid configuration.
type ConfigCase = (&'static str, fn(&mut Config));

#[test]
fn test_config_rejects_mixed_address_families() {
    let v6: IpAddr = "2001:db8::10".parse().unwrap();
    let cases: [ConfigCase; 5] = [
        ("bind_addr", |c| {
            c.bind_addr = "0.0.0.0:5060".parse().unwrap()
        }),
        ("sip_advertised_addr", |c| {
            c.sip_advertised_addr = Some("192.0.2.10:5060".parse().unwrap())
        }),
        ("tls_bind_addr", |c| {
            c.tls_bind_addr = Some("0.0.0.0:5061".parse().unwrap())
        }),
        ("tls_advertised_addr", |c| {
            c.tls_advertised_addr = Some("192.0.2.10:5061".parse().unwrap())
        }),
        ("media_public_addr", |c| {
            c.media_public_addr = Some("192.0.2.10:0".parse().unwrap())
        }),
    ];
    for (field, mutate) in cases {
        let mut c = Config::on("alice", v6, 5060);
        mutate(&mut c);
        match c.validate() {
            Err(SessionError::ConfigError(message)) => {
                assert!(message.starts_with(field), "{field}: {message}");
                assert!(message.contains("one address family"), "{message}");
            }
            other => panic!("{field}: expected a family-mismatch error, got {other:?}"),
        }
    }

    // The same fields of the bound family are accepted, including the
    // unspecified address of that family.
    let mut c = Config::on("alice", v6, 5060);
    c.bind_addr = "[::]:5060".parse().unwrap();
    c.sip_advertised_addr = Some("[2001:db8::10]:5060".parse().unwrap());
    c.media_public_addr = Some("[2001:db8::10]:0".parse().unwrap());
    c.validate().expect("IPv6-only config is valid");

    // An IPv4 local_ip with an IPv6 bind is just as mixed.
    let mut c = Config::local("alice", 5060);
    c.bind_addr = "[::1]:5060".parse().unwrap();
    assert!(matches!(c.validate(), Err(SessionError::ConfigError(_))));
}

#[test]
fn test_config_rejects_ipv6_zone_identifiers() {
    let link_local: IpAddr = "fe80::1".parse().unwrap();
    let mut c = Config::on("alice", link_local, 5060);
    c.bind_addr = SocketAddr::V6(std::net::SocketAddrV6::new(
        "fe80::1".parse().unwrap(),
        5060,
        0,
        2,
    ));
    match c.validate() {
        Err(SessionError::ConfigError(message)) => {
            assert!(message.contains("zone identifier"), "{message}");
        }
        other => panic!("expected a zone-identifier error, got {other:?}"),
    }
}

// ── Config::default ─────────────────────────────────────────────────────────

#[test]
fn test_config_default() {
    let c = Config::default();
    assert_eq!(c.sip_port, 5060);
    assert_eq!(c.local_uri, "sip:user@127.0.0.1:5060");
    assert!(c.auto_180_ringing);
    assert!(c.auto_100_trying);
    assert!(!c.fast_auto_accept_incoming_calls);
    assert!(!c.cleanup_diagnostics);
    assert!(!c.cleanup_diagnostic_events);
    assert!(!c.srtp_diagnostics);
    assert!(!c.rtp_diagnostics);
    assert!(!c.media_sdp_diagnostics);
    assert_eq!(c.media_mode, MediaMode::Enabled);
    // 0.4.0: offers carry a=rtcp-mux by default; strict mode stays opt-in.
    assert!(c.offer_rtcp_mux);
    assert!(!c.rtcp_mux_required);
    assert_eq!(
        c.rtp_session_buffer_config,
        RtpSessionBufferConfig::default()
    );
    assert_eq!(
        c.rtp_transport_buffer_config,
        RtpTransportBufferConfig::default()
    );
    assert_eq!(c.media_session_controller_config.capacity_hint, 0);
    assert_eq!(c.media_session_controller_config.rtp_buffer_size, 480);
    assert_eq!(
        c.media_session_controller_config.rtp_buffer_initial_count,
        32
    );
    assert_eq!(c.media_session_controller_config.rtp_buffer_max_count, 128);
}

#[test]
fn test_config_media_port_validation() {
    let mut c = Config::local("alice", 5060).with_media_ports(40_000, 39_999);
    assert!(c.validate().is_err());

    c = Config::local("alice", 5060).with_media_ports(1_023, 2_000);
    assert!(c.validate().is_err());

    c = Config::local("alice", 5060).with_media_ports(40_000, 40_000);
    assert!(c.validate().is_ok());
}

#[test]
fn test_config_graduated_perf_knobs_are_configurable() {
    let session_buffers = RtpSessionBufferConfig {
        sender_channel_capacity: 8,
        receiver_channel_capacity: 4,
        event_channel_capacity: 16,
    };
    let transport_buffers = RtpTransportBufferConfig {
        event_channel_capacity: 12,
        recv_buffer_size: 2048,
        rtcp_recv_buffer_size: 1024,
    };
    let media_controller_config = MediaSessionControllerConfig {
        rtp_buffer_size: 960,
        rtp_buffer_initial_count: 8,
        rtp_buffer_max_count: 32,
        ..Default::default()
    };

    let c = Config::local("alice", 5060)
        .with_auto_180_ringing(false)
        .with_auto_100_trying(false)
        .with_fast_auto_accept_incoming_calls(true)
        .with_sip_udp_parse_workers(4)
        .with_sip_udp_parse_queue_capacity(8192)
        .with_global_event_channel_capacity(16_384)
        .with_media_session_capacity(4096)
        .with_media_port_capacity(16_384, 1024)
        .with_media_session_controller_config(media_controller_config)
        .with_rtp_session_buffer_config(session_buffers)
        .with_rtp_transport_buffer_config(transport_buffers)
        .with_sip_udp_diagnostics(true)
        .with_media_setup_diagnostics(true)
        .with_cleanup_diagnostics(true)
        .with_cleanup_diagnostic_events(true)
        .with_srtp_diagnostics(true)
        .with_rtp_diagnostics(true)
        .with_media_sdp_diagnostics(true)
        .with_signaling_only_media(9);

    assert!(!c.auto_180_ringing);
    assert!(!c.auto_100_trying);
    assert!(c.fast_auto_accept_incoming_calls);
    assert_eq!(c.sip_udp_parse_workers, Some(4));
    assert_eq!(c.sip_udp_parse_queue_capacity, Some(8192));
    assert_eq!(c.global_event_channel_capacity, 16_384);
    assert_eq!(c.media_session_capacity, Some(4096));
    assert_eq!(c.media_port_start, 16_384);
    assert_eq!(c.media_port_end, 17_407);
    assert_eq!(c.media_port_capacity, Some(1024));
    assert_eq!(c.rtp_session_buffer_config, session_buffers);
    assert_eq!(c.rtp_transport_buffer_config, transport_buffers);
    assert_eq!(c.media_session_controller_config.rtp_buffer_size, 960);
    assert_eq!(
        c.media_session_controller_config.rtp_buffer_initial_count,
        8
    );
    assert_eq!(c.media_session_controller_config.rtp_buffer_max_count, 32);
    assert!(c.sip_udp_diagnostics);
    assert!(c.media_setup_diagnostics);
    assert!(c.cleanup_diagnostics);
    assert!(c.cleanup_diagnostic_events);
    assert!(c.srtp_diagnostics);
    assert!(c.rtp_diagnostics);
    assert!(c.media_sdp_diagnostics);
    assert_eq!(c.media_mode, MediaMode::SignalingOnly { sdp_rtp_port: 9 });
}

#[test]
fn test_config_pbx_media_server_performance_recipe() {
    let c = Config::local("alice", 5060).with_pbx_media_server_performance(2_000);

    assert!(!c.auto_180_ringing);
    assert!(!c.auto_100_trying);
    assert!(c.fast_auto_accept_incoming_calls);
    assert_eq!(c.sip_udp_recv_buffer_size, Some(8_388_608));
    assert_eq!(c.sip_udp_send_buffer_size, Some(8_388_608));
    assert_eq!(c.sip_udp_parse_workers, Some(4));
    assert_eq!(c.sip_udp_parse_queue_capacity, Some(2_000));
    assert_eq!(c.sip_udp_parse_dispatch, Some(UdpParseDispatch::RoundRobin));
    assert_eq!(c.sip_transaction_dispatch_workers, Some(2));
    assert_eq!(c.sip_dialog_dispatch_workers, Some(4));
    assert_eq!(c.session_event_dispatcher_workers, 4);
    assert_eq!(c.sip_transaction_command_channel_capacity, Some(128));
    assert_eq!(c.server_call_capacity, Some(2_000));
    assert_eq!(c.server_call_admission_limit, Some(2_000));
    assert_eq!(c.server_call_admission_soft_limit, Some(1_800));
    assert_eq!(c.server_call_admission_pacing_delay_ms, Some(1));
    assert_eq!(c.server_overload_retry_after_secs, Some(1));
    assert_eq!(c.media_port_start, 16_384);
    assert_eq!(c.media_port_end, 65_535);
    assert_eq!(c.media_port_capacity, Some(49_152));
    assert_eq!(c.media_session_capacity, Some(2_000));
    assert_eq!(c.media_mode, MediaMode::Enabled);
}

#[test]
fn test_config_signaling_only_server_high_performance_recipe() {
    let c = Config::local("alice", 5060).with_signaling_only_server_high_performance(2_000, 9);

    assert!(c.fast_auto_accept_incoming_calls);
    assert_eq!(c.sip_udp_parse_workers, Some(4));
    assert_eq!(c.sip_udp_parse_dispatch, Some(UdpParseDispatch::RoundRobin));
    assert_eq!(c.sip_transaction_dispatch_workers, Some(2));
    assert_eq!(c.sip_dialog_dispatch_workers, Some(4));
    assert_eq!(c.sip_transaction_command_channel_capacity, Some(128));
    assert_eq!(c.server_call_capacity, Some(2_000));
    assert_eq!(c.server_call_admission_limit, Some(2_000));
    assert_eq!(c.server_call_admission_soft_limit, Some(1_800));
    assert_eq!(c.server_call_admission_pacing_delay_ms, Some(1));
    assert_eq!(c.server_overload_retry_after_secs, Some(1));
    assert_eq!(c.media_mode, MediaMode::SignalingOnly { sdp_rtp_port: 9 });
}

#[test]
fn test_carrier_burst_recipes_provision_dialog_causal_lanes() {
    let balanced = Config::local("bob", 5060)
        .try_with_performance_config(
            PerformanceConfig::profile("carrier-burst-balanced").with_capacity(8_500),
        )
        .unwrap();
    let high_density = Config::local("bob", 5060)
        .try_with_performance_config(
            PerformanceConfig::profile("carrier-burst-high-density").with_capacity(12_500),
        )
        .unwrap();

    assert_eq!(balanced.sip_dialog_dispatch_workers, Some(16));
    assert_eq!(high_density.sip_dialog_dispatch_workers, Some(32));
}

#[test]
fn test_carrier_burst_uac_high_density_provisions_existing_delivery_lanes_only() {
    let c = Config::local("alice", 5060)
        .try_with_performance_config(
            PerformanceConfig::profile("carrier-burst-uac-high-density").with_capacity(782),
        )
        .unwrap();

    assert_eq!(c.sip_udp_parse_workers, Some(4));
    assert_eq!(c.sip_udp_parse_queue_capacity, Some(782));
    assert_eq!(c.sip_udp_parse_dispatch, Some(UdpParseDispatch::RoundRobin));
    assert_eq!(c.sip_transaction_dispatch_workers, Some(4));
    assert_eq!(c.sip_transaction_dispatch_queue_capacity, Some(782));
    assert_eq!(c.sip_dialog_dispatch_workers, Some(8));
    assert_eq!(c.sip_dialog_dispatch_queue_capacity, Some(782));
    assert_eq!(c.session_event_dispatcher_workers, 16);
    assert_eq!(c.session_event_dispatcher_channel_capacity, 782);
    assert_eq!(c.sip_transaction_command_channel_capacity, Some(512));
    assert!(!c.fast_auto_accept_incoming_calls);
    assert_eq!(c.server_call_capacity, None);
    assert_eq!(c.server_call_admission_limit, None);
    assert_eq!(c.server_call_admission_soft_limit, None);
    assert_eq!(c.active_call_no_media_timeout_secs, 0);
    assert_eq!(c.active_call_media_idle_timeout_secs, 0);
}

#[test]
fn test_config_profile_defaults_can_be_overridden_after_profile() {
    let c = Config::local("alice", 5060)
        .with_pbx_media_server_performance(2_000)
        .with_sip_transaction_command_channel_capacity(256)
        .with_sip_udp_parse_workers(2)
        .with_sip_udp_parse_dispatch(UdpParseDispatch::SourceHash);

    assert_eq!(c.sip_transaction_command_channel_capacity, Some(256));
    assert_eq!(c.sip_udp_parse_workers, Some(2));
    assert_eq!(c.sip_udp_parse_dispatch, Some(UdpParseDispatch::SourceHash));
}

#[test]
fn test_config_profile_rejects_invalid_capacity() {
    let err = Config::local("alice", 5060)
        .try_with_performance_config(PerformanceConfig::pbx_media_server(0))
        .unwrap_err();
    let SessionError::ConfigError(detail) = &err else {
        panic!("expected typed ConfigError, got {err:?}");
    };
    assert!(detail.contains("capacity"));
    assert!(!err.to_string().contains(detail));
}

#[test]
fn test_config_can_load_custom_performance_recipe_yaml() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recipes.yaml");
    std::fs::write(
        &path,
        r#"
version: 1
performanceProfiles:
  custom-pbx:
    requiresCapacity: true
    config:
      channelCapacity: "$capacity"
      auto180Ringing: false
      auto100Trying: false
      fastAutoAcceptIncomingCalls: true
      sipUdpDiagnostics: true
      sipTransactionTimingDiagnostics: true
      sipDialogTimingDiagnostics: true
      mediaSetupDiagnostics: true
      cleanupDiagnostics: true
      cleanupDiagnosticEvents: false
      sipUdpParseWorkers: 2
      sipUdpParseDispatch: round-robin
      sipTransactionCommandChannelCapacity: 64
      serverCallAdmissionLimit: "$capacity"
      serverCallAdmissionSoftLimit: "$capacity90Percent"
      serverCallAdmissionPacingDelayMs: 3
      serverOverloadRetryAfterSecs: 2
      mediaMode: enabled
      mediaSessionCapacity: "$capacity"
      rtpSessionBufferConfig:
        senderChannelCapacity: 8
        receiverChannelCapacity: 4
        eventChannelCapacity: 12
      rtpTransportBufferConfig:
        eventChannelCapacity: 10
        recvBufferSize: 2048
        rtcpRecvBufferSize: 1024
      mediaSessionControllerConfig:
        audioFramePool:
          initialSize: 8
          maxSize: 32
          sampleRate: 8000
          channels: 1
          samplesPerFrame: 160
        rtpBufferSize: 960
        rtpBufferInitialCount: 8
        rtpBufferMaxCount: 32
"#,
    )
    .unwrap();

    let c = Config::local("alice", 5060)
        .try_with_performance_config(
            PerformanceConfig::profile("custom-pbx")
                .with_capacity(321)
                .with_recipe_path(&path),
        )
        .unwrap();

    assert_eq!(c.incoming_call_channel_capacity, 321);
    assert!(!c.auto_180_ringing);
    assert!(!c.auto_100_trying);
    assert!(c.fast_auto_accept_incoming_calls);
    assert!(c.sip_udp_diagnostics);
    assert!(c.sip_transaction_timing_diagnostics);
    assert!(c.sip_dialog_timing_diagnostics);
    assert!(c.media_setup_diagnostics);
    assert!(c.cleanup_diagnostics);
    assert!(!c.cleanup_diagnostic_events);
    assert_eq!(c.sip_udp_parse_workers, Some(2));
    assert_eq!(c.sip_udp_parse_dispatch, Some(UdpParseDispatch::RoundRobin));
    assert_eq!(c.sip_transaction_command_channel_capacity, Some(64));
    assert_eq!(c.server_call_admission_limit, Some(321));
    assert_eq!(c.server_call_admission_soft_limit, Some(289));
    assert_eq!(c.server_call_admission_pacing_delay_ms, Some(3));
    assert_eq!(c.server_overload_retry_after_secs, Some(2));
    assert_eq!(c.media_session_capacity, Some(321));
    assert_eq!(c.media_mode, MediaMode::Enabled);
    assert_eq!(c.rtp_session_buffer_config.sender_channel_capacity, 8);
    assert_eq!(c.rtp_session_buffer_config.receiver_channel_capacity, 4);
    assert_eq!(c.rtp_session_buffer_config.event_channel_capacity, 12);
    assert_eq!(c.rtp_transport_buffer_config.event_channel_capacity, 10);
    assert_eq!(c.rtp_transport_buffer_config.recv_buffer_size, 2048);
    assert_eq!(c.rtp_transport_buffer_config.rtcp_recv_buffer_size, 1024);
    assert_eq!(c.media_session_controller_config.rtp_buffer_size, 960);
    assert_eq!(
        c.media_session_controller_config.rtp_buffer_initial_count,
        8
    );
    assert_eq!(c.media_session_controller_config.rtp_buffer_max_count, 32);
}

// ── Different names ─────────────────────────────────────────────────────────

#[test]
fn test_config_name_in_uri() {
    let c1 = Config::local("alice", 5060);
    let c2 = Config::local("bob", 5060);
    assert!(c1.local_uri.contains("alice"));
    assert!(c2.local_uri.contains("bob"));
    assert_ne!(c1.local_uri, c2.local_uri);
}

#[test]
fn test_config_lan_pbx_profile_sets_advertised_addresses() {
    let bind: SocketAddr = "0.0.0.0:5060".parse().unwrap();
    let advertised: SocketAddr = "192.0.2.10:5060".parse().unwrap();
    let c = Config::lan_pbx("alice", bind, advertised);
    assert_eq!(c.bind_addr, bind);
    assert_eq!(c.sip_advertised_addr, Some(advertised));
    assert_eq!(c.media_public_addr.unwrap().ip(), advertised.ip());
    assert_eq!(
        c.media_public_addr.unwrap().port(),
        0,
        "LAN PBX media public address must not reuse the SIP port; SDP should advertise the allocated RTP port"
    );
}

#[test]
fn advertised_address_builders_separate_private_bind_and_public_wire_addresses() {
    let signaling: SocketAddr = "203.0.113.10:5060".parse().unwrap();
    let media: SocketAddr = "203.0.113.10:0".parse().unwrap();
    let c = Config::on("bridge", "10.0.0.10".parse().unwrap(), 5060)
        .with_sip_advertised_addr(signaling)
        .with_media_public_addr(media);

    assert_eq!(c.bind_addr, "10.0.0.10:5060".parse::<SocketAddr>().unwrap());
    assert_eq!(c.sip_advertised_addr, Some(signaling));
    assert_eq!(c.media_public_addr, Some(media));
    c.validate().expect("valid split bind/advertise config");

    // Config diagnostics expose only presence, never routable addresses.
    let rendered = format!("{c:?}");
    assert!(rendered.contains("media_public_address_configured: true"));
    assert!(!rendered.contains("203.0.113.10"));
    assert!(!rendered.contains("10.0.0.10"));
}

#[test]
fn srtp_keying_builder_selects_dtls_without_changing_offer_policy() {
    let config = Config::local("alice", 5060).with_srtp_keying(SrtpKeyingMode::DtlsSrtp);
    assert_eq!(config.srtp_keying, SrtpKeyingMode::DtlsSrtp);
    assert!(!config.offer_srtp);
    assert!(!config.srtp_required);
}

#[test]
fn rtcp_mux_offer_is_default_on_for_every_profile_and_can_be_disabled() {
    for config in [Config::default(), Config::local("alice", 5060)] {
        assert!(config.offer_rtcp_mux);
        assert!(!config.rtcp_mux_required);
        assert!(format!("{config:?}").contains("offer_rtcp_mux: true"));
    }
    let mut config = Config::local("alice", 5060);
    config.offer_rtcp_mux = false;
    assert!(format!("{config:?}").contains("offer_rtcp_mux: false"));
}

#[test]
fn rtcp_non_mux_is_default_off_for_every_profile_and_has_a_builder() {
    for config in [Config::default(), Config::local("alice", 5060)] {
        assert!(!config.rtcp_non_mux);
        assert!(format!("{config:?}").contains("rtcp_non_mux: false"));
    }
    let config = Config::local("alice", 5060).with_rtcp_non_mux(true);
    assert!(config.rtcp_non_mux);
    assert!(format!("{config:?}").contains("rtcp_non_mux: true"));
}

#[test]
fn dtls_setup_role_builder_selects_active() {
    let config = Config::local("alice", 5060).with_dtls_setup_role(DtlsSetupRole::Active);
    assert_eq!(config.dtls_setup_role, DtlsSetupRole::Active);
}

#[cfg(feature = "dtls-srtp")]
#[test]
fn dtls_srtp_accepts_a_single_supported_profile() {
    let mut config = Config::local("alice", 5060)
        .with_srtp_keying(SrtpKeyingMode::DtlsSrtp)
        .with_dtls_setup_role(DtlsSetupRole::Active);
    config.offer_srtp = true;
    config.srtp_required = true;
    config.srtp_offered_suites = vec![CryptoSuite::AesCm128HmacSha1_32];

    config.validate().expect("valid DTLS-SRTP profile policy");
}

#[cfg(feature = "dtls-srtp")]
#[test]
fn dtls_srtp_rejects_sdes_only_profiles() {
    let mut config = Config::local("alice", 5060).with_srtp_keying(SrtpKeyingMode::DtlsSrtp);
    config.offer_srtp = true;
    config.srtp_required = true;
    config.srtp_offered_suites = vec![CryptoSuite::AesCm256HmacSha1_80];

    let error = config
        .validate()
        .expect_err("AES-256 has no DTLS-SRTP protection profile mapping");
    match error {
        SessionError::ConfigError(message) => {
            assert!(message.contains("supports only AES_CM_128"), "{message}")
        }
        other => panic!("unexpected validation failure: {other:?}"),
    }
}

#[cfg(not(feature = "dtls-srtp"))]
#[test]
fn dtls_srtp_selection_fails_closed_when_the_cargo_feature_is_absent() {
    let mut config = Config::local("alice", 5060).with_srtp_keying(SrtpKeyingMode::DtlsSrtp);
    config.offer_srtp = true;
    config.srtp_required = true;

    let error = config
        .validate()
        .expect_err("DTLS feature must be required");
    match error {
        SessionError::ConfigError(message) => {
            assert!(message.contains("dtls-srtp Cargo feature"), "{message}")
        }
        other => panic!("unexpected validation failure: {other:?}"),
    }
}

#[cfg(feature = "dtls-srtp")]
#[test]
fn dtls_srtp_selection_rejects_signaling_only_media() {
    let mut config = Config::local("alice", 5060).with_srtp_keying(SrtpKeyingMode::DtlsSrtp);
    config.offer_srtp = true;
    config.srtp_required = true;
    config.media_mode = MediaMode::SignalingOnly { sdp_rtp_port: 9 };

    let error = config
        .validate()
        .expect_err("DTLS requires an owned media transport");
    match error {
        SessionError::ConfigError(message) => {
            assert!(
                message.contains("DTLS-SRTP requires enabled media"),
                "{message}"
            )
        }
        other => panic!("unexpected validation failure: {other:?}"),
    }
}

#[test]
fn unspecified_advertised_addresses_fail_startup_validation() {
    let signaling =
        Config::local("bridge", 5060).with_sip_advertised_addr("0.0.0.0:5060".parse().unwrap());
    assert!(signaling.validate().is_err());

    let media = Config::local("bridge", 5060).with_media_public_addr("0.0.0.0:0".parse().unwrap());
    assert!(media.validate().is_err());
}

#[test]
fn nat_policy_is_a_source_compatible_sidecar() {
    let policy = SymmetricRtpPolicy {
        probation_packets: 5,
        max_rebindings: 1,
        ..SymmetricRtpPolicy::default()
    };
    let nat = SipNatConfig::default().with_symmetric_rtp_policy(policy);
    assert_eq!(nat.symmetric_rtp, policy);
    assert_eq!(Config::local("bridge", 5060).sip_port, 5060);
}

/// The symmetric-RTP latch policy rides on `SipRuntimeConfig` (non-exhaustive,
/// so no struct literal breaks): safe by default, legacy one call away.
#[test]
fn runtime_config_carries_the_symmetric_rtp_latch_policy() {
    let runtime = SipRuntimeConfig::default();
    assert_eq!(
        runtime.symmetric_rtp_latch_policy(),
        SymmetricRtpLatchPolicy::LearnAtSetup
    );
    let strict = runtime.with_symmetric_rtp_latch_policy(SymmetricRtpLatchPolicy::NatAware);
    assert_eq!(
        strict.symmetric_rtp_latch_policy(),
        SymmetricRtpLatchPolicy::NatAware
    );
    let legacy = runtime.with_symmetric_rtp_latch_policy(SymmetricRtpLatchPolicy::Any);
    assert_eq!(
        legacy.symmetric_rtp_latch_policy(),
        SymmetricRtpLatchPolicy::Any
    );
    assert_eq!(legacy.nat(), runtime.nat());
    assert_eq!(legacy.sdes_base64_mode(), runtime.sdes_base64_mode());
}

#[test]
fn test_config_asterisk_registered_flow_profile() {
    let c = Config::asterisk_tls_registered_flow(
        "alice",
        "127.0.0.1:5060".parse().unwrap(),
        "urn:uuid:00000000-0000-0000-0000-000000000001",
    );
    assert_eq!(c.sip_tls_mode, SipTlsMode::ClientOnly);
    assert_eq!(c.sip_contact_mode, SipContactMode::RegisteredFlowSymmetric);
    assert!(c.offer_srtp);
    assert!(c.srtp_required);
}

#[test]
fn test_config_carrier_sbc_profile() {
    let c = Config::carrier_sbc(
        "trunk",
        "0.0.0.0:5060".parse().unwrap(),
        "198.51.100.20:5061".parse().unwrap(),
        "sips:sbc.example.com:5061;lr",
        "urn:uuid:00000000-0000-0000-0000-000000000002",
    );
    assert_eq!(c.sip_tls_mode, SipTlsMode::ClientOnly);
    assert_eq!(c.sip_contact_mode, SipContactMode::RegisteredFlowRfc5626);
    assert_eq!(
        c.outbound_proxy_uri.as_deref(),
        Some("sips:sbc.example.com:5061;lr")
    );
    assert!(c.offer_srtp);
    assert!(c.srtp_required);
}

// ── Media quality sampling ─────────────────────────────────────────────────

#[test]
fn media_quality_interval_is_off_by_default_and_rejects_zero() {
    use std::time::Duration;

    let default = Config::local("alice", 5060);
    assert_eq!(default.media_quality_interval, None);
    assert!(default.validate().is_ok());

    let every = Duration::from_secs(5);
    let enabled = Config::local("alice", 5060).with_media_quality_interval(every);
    assert_eq!(enabled.media_quality_interval, Some(every));
    assert!(enabled.validate().is_ok());

    let zero = Config::local("alice", 5060).with_media_quality_interval(Duration::ZERO);
    assert!(matches!(zero.validate(), Err(SessionError::ConfigError(_))));
}

// ── RFC 4028 session-timer floor ────────────────────────────────────────────

#[test]
fn session_timer_values_below_the_rfc4028_floor_are_rejected() {
    // RFC 4028 §5: Min-SE MUST NOT be less than 90 seconds.
    let mut config = Config::local("alice", 5060);
    config.session_timer_secs = Some(1800);
    config
        .validate()
        .expect("1800 s with the default 90 s Min-SE is valid");

    config.session_timer_min_se = 89;
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));
    config.session_timer_min_se = 90;

    config.session_timer_secs = Some(89);
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));
    config.session_timer_secs = Some(90);
    config.validate().expect("90 s is the floor itself");

    // The proposed interval may not undercut our own Min-SE.
    config.session_timer_min_se = 600;
    config.session_timer_secs = Some(300);
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));

    // Disabled timers carry no interval to check, but Min-SE still governs
    // what an incoming request may ask for.
    config.session_timer_secs = None;
    config.session_timer_min_se = 30;
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));
}

#[cfg(feature = "test-hooks")]
#[test]
fn short_session_timers_need_the_test_escape_hatch() {
    let mut config = Config::local("alice", 5060);
    config.session_timer_secs = Some(4);
    config.session_timer_min_se = 2;
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));
    config.session_timer_allow_short_intervals_for_testing = true;
    config.validate().expect("test-only short intervals");
    // Even then the interval may not undercut Min-SE, and 0 is not an interval.
    config.session_timer_secs = Some(1);
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));
    config.session_timer_secs = Some(0);
    config.session_timer_min_se = 0;
    assert!(matches!(
        config.validate(),
        Err(SessionError::ConfigError(_))
    ));
}
