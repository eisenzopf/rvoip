//! One high-level rvoip voice-agent server for SIP or WebRTC callers.
//!
//! Only the listener configuration changes with `--transport`; admission,
//! the call handler, and teardown all use the same code.

use std::error::Error;
use std::net::SocketAddr;

use clap::{Parser, ValueEnum};
use rvoip::app::{
    Agent, AssignmentPolicy, Call, CallerPolicy, Capability, Role, RvoipApp, SipConfig, UserPolicy,
    WebRtcConfig,
};
use rvoip::vapi::{
    VapiAdapter, VapiApiKey, VapiAssistant, VapiAudioFormat, VapiCallOptions, VapiConfig,
};
use tracing::info;

type AnyError = Box<dyn Error + Send + Sync>;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum InboundTransport {
    Sip,
    Webrtc,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum AudioMode {
    /// PCMU for SIP and PCM16 for WebRTC.
    Auto,
    /// Raw 8 kHz G.711 μ-law.
    Mulaw,
    /// Raw signed little-endian 16 kHz PCM.
    Pcm16,
}

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Accept SIP or WebRTC calls and attach a Vapi voice agent"
)]
struct Args {
    /// Caller-facing transport.
    #[arg(long, value_enum, default_value_t = InboundTransport::Sip)]
    transport: InboundTransport,

    /// Listener bind address. Defaults to 127.0.0.1:5060 for SIP and
    /// 127.0.0.1:8081 for WebRTC WebSocket signaling.
    #[arg(long)]
    bind: Option<SocketAddr>,

    /// Concrete SIP Via/Contact and RTP SDP address. Required with an
    /// unspecified SIP bind such as 0.0.0.0:5060.
    #[arg(long)]
    sip_advertise: Option<SocketAddr>,

    /// Optional public RTP address for SIP SDP. Port 0 retains each locally
    /// allocated media port. Defaults to the --sip-advertise IP.
    #[arg(long)]
    rtp_advertise: Option<SocketAddr>,

    /// SIP realm/domain used by the high-level server.
    #[arg(long, default_value = "vapi.local")]
    sip_domain: String,

    /// Saved Vapi assistant ID. Falls back to VAPI_ASSISTANT_ID.
    #[arg(long)]
    assistant_id: Option<String>,

    /// Vapi WebSocket audio mode.
    #[arg(long, value_enum, default_value_t = AudioMode::Auto)]
    audio: AudioMode,
}

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rvoip_sip_dialog=warn,webrtc=warn".into()),
        )
        .init();
    let _ = rustls::crypto::ring::default_provider().install_default();

    let args = Args::parse();
    let api_key = VapiApiKey::new(std::env::var("VAPI_API_KEY").map_err(|_| {
        "VAPI_API_KEY is required; create a private API key in the Vapi dashboard"
    })?)?;
    let assistant = load_assistant(args.assistant_id.clone())?;
    let audio_format = resolve_audio_format(args.transport, args.audio);

    let vapi = VapiAdapter::new(VapiConfig::new(api_key))?;
    let agent = Agent::vapi(
        vapi.clone(),
        VapiCallOptions::new(assistant).with_audio_format(audio_format),
    );

    let app = build_app(&args, agent).await?;
    // The first call would register the adapter. Doing it now reports a
    // conflict before anyone calls.
    app.orchestrator().register(vapi)?;

    print_ready(&app, &args, audio_format);
    app.run().await?;
    Ok(())
}

/// Runs once for every caller. The caller is hung up when it returns, or when
/// it fails.
async fn answer(call: Call, agent: Agent) -> rvoip::app::AppResult<()> {
    info!(call_id = %call.id(), "caller accepted; connecting the Vapi agent");
    let agent = call.connect_agent(agent).await?;
    let reason = agent.ended().await;
    // `AgentEndReason::Failed` is where a real service would connect a person,
    // with `call.connect_user("alice")`.
    info!(call_id = %call.id(), ?reason, "the Vapi agent left");
    Ok(())
}

async fn build_app(args: &Args, agent: Agent) -> Result<RvoipApp, AnyError> {
    let builder = RvoipApp::builder()
        // Every caller is assigned to a user, even when an agent answers.
        .users(UserPolicy::named(["vapi-agent"]))
        .router(AssignmentPolicy::fixed("vapi-agent"))
        .on_call(move |call| answer(call, agent.clone()));

    let app = match args.transport {
        InboundTransport::Sip => {
            let bind = args
                .bind
                .unwrap_or_else(|| "127.0.0.1:5060".parse().expect("valid SIP default"));
            if bind.ip().is_unspecified() && args.sip_advertise.is_none() {
                return Err(
                    "--sip-advertise is required when --bind uses an unspecified SIP address"
                        .into(),
                );
            }
            let mut sip = SipConfig::bind(bind.to_string())
                .domain(args.sip_domain.clone())
                .allow(Role::Caller, [Capability::Voice]);
            if let Some(advertised) = args.sip_advertise {
                sip = sip.advertised_addr(advertised);
            }
            if let Some(media_public) = args.rtp_advertise {
                sip = sip.media_public_addr(media_public);
            }
            builder
                .callers(CallerPolicy::sip_only())
                .sip(sip)
                .build()
                .await?
        }
        InboundTransport::Webrtc => {
            if args.sip_advertise.is_some() || args.rtp_advertise.is_some() {
                return Err(
                    "--sip-advertise and --rtp-advertise are only valid with --transport sip"
                        .into(),
                );
            }
            let bind = args
                .bind
                .unwrap_or_else(|| "127.0.0.1:8081".parse().expect("valid WebRTC default"));
            builder
                .callers(CallerPolicy::webrtc_only())
                .webrtc(WebRtcConfig::ws(bind.to_string()).allow(Role::Caller, [Capability::Voice]))
                .build()
                .await?
        }
    };
    Ok(app)
}

fn load_assistant(cli_id: Option<String>) -> Result<VapiAssistant, AnyError> {
    if let Some(id) = cli_id.or_else(|| std::env::var("VAPI_ASSISTANT_ID").ok()) {
        if id.trim().is_empty() {
            return Err("the Vapi assistant ID cannot be empty".into());
        }
        return Ok(VapiAssistant::saved(id));
    }

    if let Ok(raw) = std::env::var("VAPI_TRANSIENT_ASSISTANT_JSON") {
        let definition: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|_| "VAPI_TRANSIENT_ASSISTANT_JSON must contain a JSON object")?;
        if !definition.is_object() {
            return Err("VAPI_TRANSIENT_ASSISTANT_JSON must contain a JSON object".into());
        }
        return Ok(VapiAssistant::transient(definition));
    }

    Err("set VAPI_ASSISTANT_ID, pass --assistant-id, or set VAPI_TRANSIENT_ASSISTANT_JSON".into())
}

fn resolve_audio_format(transport: InboundTransport, audio: AudioMode) -> VapiAudioFormat {
    match audio {
        AudioMode::Auto => match transport {
            InboundTransport::Sip => VapiAudioFormat::MuLaw8Khz,
            InboundTransport::Webrtc => VapiAudioFormat::PcmS16Le16Khz,
        },
        AudioMode::Mulaw => VapiAudioFormat::MuLaw8Khz,
        AudioMode::Pcm16 => VapiAudioFormat::PcmS16Le16Khz,
    }
}

fn print_ready(app: &RvoipApp, args: &Args, audio_format: VapiAudioFormat) {
    let addresses = app.addresses();
    println!();
    println!("=== rvoip Vapi voice-agent server ===");
    println!("transport:    {:?}", args.transport);
    println!("audio format: {audio_format:?}");
    match args.transport {
        InboundTransport::Sip => {
            let bind = addresses.sip.expect("configured SIP address");
            let advertised = args.sip_advertise.unwrap_or(bind);
            println!("SIP bind:      {bind}");
            println!("SIP address:   sip:vapi@{advertised}");
        }
        InboundTransport::Webrtc => {
            let bind = addresses
                .webrtc_ws
                .expect("configured WebRTC signaling address");
            println!("WebRTC WS:     ws://{bind}");
        }
    }
    println!("waiting for callers; Ctrl-C stops the server");
    println!();
}
