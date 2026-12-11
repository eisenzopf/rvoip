//! CPAL audio I/O bridge: pumps decoded PCM frames from
//! [`EndpointCall`](rvoip_sip::EndpointCall) into the default output device
//! and captures from the default input device into an
//! [`EndpointAudioSender`](rvoip_sip::EndpointAudioSender).
//!
//! Implementation detail of the `sip_client` example; see [`super::main`].

use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc as std_mpsc, Arc, Mutex,
};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc;

use rvoip_sip::{
    EndpointAudioFrame, EndpointAudioSender, EndpointCall, NegotiatedMedia, SessionError,
};

use crate::ui::UiEvent;

pub(crate) const FRAME_MS: u32 = 20;

/// How long to wait for a call's codec after it is answered. An INVITE
/// without SDP only settles its codec when the ACK arrives.
pub(crate) const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(5);

/// The PCM format a call's outbound frames must have: the negotiated clock
/// rate and channel count. Media-core refuses any other frame, and one
/// refused frame ends the call's send stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallFormat {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u8,
}

impl CallFormat {
    pub(crate) fn of(media: &NegotiatedMedia) -> Self {
        Self {
            sample_rate: media.clock_rate,
            channels: media.channels.max(1),
        }
    }

    /// Samples per channel in one 20 ms frame.
    pub(crate) fn frame_samples(self) -> usize {
        frame_samples(self.sample_rate)
    }

    /// One outbound frame from per-channel `mono` samples, copied to every
    /// channel.
    pub(crate) fn frame(self, mono: Vec<i16>, timestamp: u32) -> EndpointAudioFrame {
        let samples = if self.channels == 1 {
            mono
        } else {
            mono.iter()
                .flat_map(|sample| std::iter::repeat_n(*sample, usize::from(self.channels)))
                .collect()
        };
        EndpointAudioFrame::new(samples, self.sample_rate, self.channels, timestamp)
    }
}

/// Wait for the call's negotiated codec.
pub(crate) async fn wait_for_media(
    call: &EndpointCall,
    timeout: Duration,
) -> anyhow::Result<NegotiatedMedia> {
    call.as_session_handle()
        .wait_for_negotiated_media(Some(timeout))
        .await
        .map_err(|err| anyhow::anyhow!("no codec negotiated: {err}"))
}

/// The call's format now, or `previous` if it cannot be read. Senders call
/// this before every frame, so a re-INVITE that changes the codec (a
/// hold/resume answered with PCMA/8000 instead of PCMA/16000, say) is
/// followed rather than ending the send stream.
pub(crate) async fn current_format(call: &EndpointCall, previous: CallFormat) -> CallFormat {
    match call.negotiated_media().await {
        Ok(Some(media)) => CallFormat::of(&media),
        _ => previous,
    }
}

/// Samples in one 20 ms frame at `sample_rate`.
pub(crate) fn frame_samples(sample_rate: u32) -> usize {
    (sample_rate * FRAME_MS / 1_000) as usize
}

/// `PCMA/16000 (PT 120)`.
pub(crate) fn codec_label(media: &NegotiatedMedia) -> String {
    format!(
        "{}/{} (PT {})",
        media.codec, media.clock_rate, media.payload_type
    )
}

/// A received frame as mono float samples, mixing interleaved channels.
pub(crate) fn frame_to_mono(frame: &EndpointAudioFrame) -> Vec<f32> {
    let samples = frame
        .samples
        .iter()
        .map(|sample| *sample as f32 / i16::MAX as f32)
        .collect::<Vec<_>>();
    mix_to_mono(&samples, usize::from(frame.channels))
}

pub(crate) async fn start_cpal_audio(
    bridge: &AudioBridge,
    call: EndpointCall,
    event_tx: &mpsc::UnboundedSender<UiEvent>,
) -> Option<RunningAudio> {
    match bridge.start(call).await {
        Ok(audio) => Some(audio),
        Err(err) => {
            let _ = event_tx.send(UiEvent::Error(format!("audio failed: {err}")));
            None
        }
    }
}

#[derive(Clone)]
pub(crate) struct AudioBridge {
    input_device: Option<String>,
    output_device: Option<String>,
    muted: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<UiEvent>,
}

impl AudioBridge {
    pub(crate) fn new(
        input_device: Option<String>,
        output_device: Option<String>,
        event_tx: mpsc::UnboundedSender<UiEvent>,
    ) -> Self {
        Self {
            input_device,
            output_device,
            muted: Arc::new(AtomicBool::new(false)),
            event_tx,
        }
    }

    pub(crate) fn toggle_muted(&self) -> bool {
        let next = !self.muted.load(Ordering::SeqCst);
        self.muted.store(next, Ordering::SeqCst);
        next
    }

    pub(crate) async fn start(&self, call: EndpointCall) -> anyhow::Result<RunningAudio> {
        let media = wait_for_media(&call, NEGOTIATION_TIMEOUT).await?;
        let format = CallFormat::of(&media);
        let codec = codec_label(&media);
        let audio = call.audio().await?;
        let (sender, mut receiver) = audio.split();
        let host = cpal::default_host();
        let input = choose_device(&host, true, self.input_device.as_deref())?;
        let output = choose_device(&host, false, self.output_device.as_deref())?;
        let input_name = input
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "input".into());
        let output_name = output
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "output".into());

        let input_config = input.default_input_config()?;
        let output_config = output.default_output_config()?;
        let input_sample_rate = input_config.sample_rate();
        let output_sample_rate = output_config.sample_rate();
        let input_channels = input_config.channels() as usize;
        let output_channels = output_config.channels() as usize;

        let (mic_tx, mut mic_rx) = mpsc::unbounded_channel::<Vec<f32>>();
        let playback_buffer = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(
            output_sample_rate as usize,
        )));
        let muted = self.muted.clone();
        let event_tx = self.event_tx.clone();
        let send_event_tx = self.event_tx.clone();

        let input_stream =
            build_input_stream(&input, &input_config.into(), input_channels, mic_tx, muted)?;
        let output_stream = build_output_stream(
            &output,
            &output_config.into(),
            output_channels,
            playback_buffer.clone(),
        )?;

        input_stream.play()?;
        output_stream.play()?;

        let input_task = tokio::spawn(async move {
            send_microphone_frames(
                &mut mic_rx,
                input_sample_rate,
                call,
                format,
                sender,
                send_event_tx,
            )
            .await;
        });

        let output_task = tokio::spawn(async move {
            while let Some(frame) = receiver.recv().await {
                let mono = frame_to_mono(&frame);
                let resampled = resample_linear(&mono, frame.sample_rate, output_sample_rate);
                if let Ok(mut buffer) = playback_buffer.lock() {
                    buffer.extend(resampled);
                    let max_len = output_sample_rate as usize * 2;
                    while buffer.len() > max_len {
                        buffer.pop_front();
                    }
                } else {
                    let _ = event_tx.send(UiEvent::Error("playback buffer poisoned".into()));
                    break;
                }
            }
        });

        let _ = self.event_tx.send(UiEvent::AudioStarted(format!(
            "{input_name} -> {output_name}, {codec}"
        )));

        Ok(RunningAudio {
            input_stream,
            output_stream,
            input_task,
            output_task,
        })
    }
}

// Audio pacing contract: emit exactly ONE 20 ms frame per interval tick — never
// pace a real-time source with a per-frame `sleep`. `tokio::time::interval`
// ticks on absolute deadlines and absorbs processing time; a per-frame `sleep`
// accumulates its own latency (deadline = elapsed + 20 ms + timer slop), so the
// effective cadence drifts to ~22 ms and starves the far end → choppy audio.
// `MissedTickBehavior::Delay` skips missed ticks instead of bursting to catch up.
//
// (Production clients should prefer the supported `rvoip-audio-device` crate,
// which also adds band-limited resampling and a click-free jitter buffer; this
// example keeps the cpal bridge inline to show the Endpoint frame path.)
async fn send_microphone_frames(
    mic_rx: &mut mpsc::UnboundedReceiver<Vec<f32>>,
    input_sample_rate: u32,
    call: EndpointCall,
    mut format: CallFormat,
    sender: EndpointAudioSender,
    event_tx: mpsc::UnboundedSender<UiEvent>,
) {
    let mut mono_buffer = Vec::<f32>::new();
    let mut timestamp = 0u32;

    let mut ticker = tokio::time::interval(Duration::from_millis(FRAME_MS as u64));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            // Emit exactly one 20 ms frame per tick.
            _ = ticker.tick() => {
                let current = current_format(&call, format).await;
                if current != format {
                    // Buffered audio is at the old rate.
                    format = current;
                    mono_buffer.clear();
                }
                let frame_len = format.frame_samples();
                let pcm: Vec<i16> = if mono_buffer.len() >= frame_len {
                    mono_buffer.drain(..frame_len).map(float_to_i16).collect()
                } else {
                    // Underrun: send silence to hold the RTP cadence.
                    vec![0i16; frame_len]
                };
                let frame = format.frame(pcm, timestamp);
                timestamp = timestamp.wrapping_add(frame_len as u32);
                if let Err(err) = sender.send(frame).await {
                    // A media failure is worth saying; the end of the call is not.
                    if matches!(err, SessionError::MediaError(_)) {
                        let _ = event_tx.send(UiEvent::Error(format!("microphone audio stopped: {err}")));
                    }
                    return;
                }
            }
            // Drain whatever the mic captured into the accumulation buffer.
            maybe = mic_rx.recv() => {
                let Some(samples) = maybe else { return };
                let resampled = resample_linear(&samples, input_sample_rate, format.sample_rate);
                mono_buffer.extend(resampled);
                // Bound the accumulation buffer so latency can't grow without
                // limit if the capture clock runs slightly faster than the
                // 20 ms send clock.
                let max_buffer = format.sample_rate as usize / 2; // 0.5 s
                if mono_buffer.len() > max_buffer {
                    let overflow = mono_buffer.len() - max_buffer;
                    mono_buffer.drain(..overflow);
                }
            }
        }
    }
}

pub(crate) struct RunningAudio {
    input_stream: cpal::Stream,
    output_stream: cpal::Stream,
    input_task: tokio::task::JoinHandle<()>,
    output_task: tokio::task::JoinHandle<()>,
}

impl Drop for RunningAudio {
    fn drop(&mut self) {
        let _ = &self.input_stream;
        let _ = &self.output_stream;
        self.input_task.abort();
        self.output_task.abort();
    }
}

fn build_input_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    tx: mpsc::UnboundedSender<Vec<f32>>,
    muted: Arc<AtomicBool>,
) -> anyhow::Result<cpal::Stream> {
    let err_fn = |err| eprintln!("input stream error: {err}");
    let sample_format = device.default_input_config()?.sample_format();
    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_input_stream(
            *config,
            move |data: &[f32], _| {
                send_input_samples(data, channels, &tx, &muted);
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            *config,
            move |data: &[i16], _| {
                let converted = data
                    .iter()
                    .map(|sample| *sample as f32 / i16::MAX as f32)
                    .collect::<Vec<_>>();
                send_input_samples(&converted, channels, &tx, &muted);
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_input_stream(
            *config,
            move |data: &[u16], _| {
                let converted = data
                    .iter()
                    .map(|sample| (*sample as f32 / u16::MAX as f32) * 2.0 - 1.0)
                    .collect::<Vec<_>>();
                send_input_samples(&converted, channels, &tx, &muted);
            },
            err_fn,
            None,
        )?,
        other => anyhow::bail!("unsupported input sample format {other:?}"),
    };
    Ok(stream)
}

fn send_input_samples(
    data: &[f32],
    channels: usize,
    tx: &mpsc::UnboundedSender<Vec<f32>>,
    muted: &AtomicBool,
) {
    if muted.load(Ordering::SeqCst) {
        let _ = tx.send(vec![0.0; data.len() / channels.max(1)]);
    } else {
        let _ = tx.send(mix_to_mono(data, channels));
    }
}

fn build_output_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    playback_buffer: Arc<Mutex<VecDeque<f32>>>,
) -> anyhow::Result<cpal::Stream> {
    let err_fn = |err| eprintln!("output stream error: {err}");
    let sample_format = device.default_output_config()?.sample_format();
    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            *config,
            move |data: &mut [f32], _| fill_output(data, channels, &playback_buffer, |s| s),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            *config,
            move |data: &mut [i16], _| fill_output(data, channels, &playback_buffer, float_to_i16),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_output_stream(
            *config,
            move |data: &mut [u16], _| {
                fill_output(data, channels, &playback_buffer, |sample| {
                    ((sample.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32) as u16
                })
            },
            err_fn,
            None,
        )?,
        other => anyhow::bail!("unsupported output sample format {other:?}"),
    };
    Ok(stream)
}

fn fill_output<T: Copy>(
    data: &mut [T],
    channels: usize,
    playback_buffer: &Arc<Mutex<VecDeque<f32>>>,
    convert: impl Fn(f32) -> T,
) {
    let zero = convert(0.0);
    if let Ok(mut buffer) = playback_buffer.lock() {
        for frame in data.chunks_mut(channels.max(1)) {
            let sample = buffer.pop_front().unwrap_or(0.0);
            let converted = convert(sample);
            for out in frame {
                *out = converted;
            }
        }
    } else {
        for out in data {
            *out = zero;
        }
    }
}

fn mix_to_mono(data: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return data.to_vec();
    }
    data.chunks(channels)
        .map(|frame| frame.iter().copied().sum::<f32>() / frame.len() as f32)
        .collect()
}

pub(crate) fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as u64 * to_rate as u64) / from_rate as u64).max(1) as usize;
    let ratio = from_rate as f32 / to_rate as f32;
    let mut output = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f32 * ratio;
        let idx = pos.floor() as usize;
        let frac = pos - idx as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        output.push(a + (b - a) * frac);
    }
    output
}

pub(crate) fn float_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

fn choose_device(
    host: &cpal::Host,
    input: bool,
    selector: Option<&str>,
) -> anyhow::Result<cpal::Device> {
    if let Some(selector) = selector {
        let devices = if input {
            host.input_devices()?
        } else {
            host.output_devices()?
        }
        .collect::<Vec<_>>();

        if let Ok(index) = selector.parse::<usize>() {
            return devices
                .into_iter()
                .nth(index)
                .ok_or_else(|| anyhow::anyhow!("audio device index {index} not found"));
        }

        let needle = selector.to_ascii_lowercase();
        return devices
            .into_iter()
            .find(|device| {
                device
                    .description()
                    .map(|d| d.name().to_ascii_lowercase().contains(&needle))
                    .unwrap_or(false)
            })
            .ok_or_else(|| anyhow::anyhow!("audio device matching '{selector}' not found"));
    }

    if input {
        host.default_input_device()
            .ok_or_else(|| anyhow::anyhow!("no default input device"))
    } else {
        host.default_output_device()
            .ok_or_else(|| anyhow::anyhow!("no default output device"))
    }
}

pub(crate) fn list_audio_devices() -> anyhow::Result<()> {
    println!("Input devices:");
    print_device_list(true);
    println!();
    println!("Output devices:");
    print_device_list(false);
    Ok(())
}

pub(crate) fn audio_device_summary(
    input_selector: Option<&str>,
    output_selector: Option<&str>,
    active_route: &str,
) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Active route: {}",
            if active_route.is_empty() {
                "stopped"
            } else {
                active_route
            }
        ),
        format!("Input selector: {}", input_selector.unwrap_or("default")),
        format!("Output selector: {}", output_selector.unwrap_or("default")),
        String::new(),
        "Input devices:".into(),
    ];

    append_device_lines(&mut lines, true);
    lines.push(String::new());
    lines.push("Output devices:".into());
    append_device_lines(&mut lines, false);
    lines
}

fn print_device_list(input: bool) {
    match collect_device_names(input, Duration::from_secs(3)) {
        Ok(names) if names.is_empty() => println!("  <none>"),
        Ok(names) => {
            for (idx, name) in names.iter().enumerate() {
                println!("  {idx}: {name}");
            }
        }
        Err(message) => println!("  <{message}>"),
    }
}

fn append_device_lines(lines: &mut Vec<String>, input: bool) {
    match collect_device_names(input, Duration::from_secs(1)) {
        Ok(names) if names.is_empty() => lines.push("  <none>".into()),
        Ok(names) => {
            for (idx, name) in names.iter().enumerate() {
                lines.push(format!("  {idx}: {name}"));
            }
        }
        Err(message) => lines.push(format!("  <{message}>")),
    }
}

fn collect_device_names(input: bool, timeout: Duration) -> Result<Vec<String>, String> {
    let (tx, rx) = std_mpsc::channel();
    std::thread::spawn(move || {
        let result = collect_device_names_inner(input).map_err(|err| err.to_string());
        let _ = tx.send(result);
    });

    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std_mpsc::RecvTimeoutError::Timeout) => {
            Err("timed out while enumerating devices".into())
        }
        Err(std_mpsc::RecvTimeoutError::Disconnected) => {
            Err("device enumeration thread stopped".into())
        }
    }
}

fn collect_device_names_inner(input: bool) -> anyhow::Result<Vec<String>> {
    let host = cpal::default_host();
    let devices = if input {
        host.input_devices()?
    } else {
        host.output_devices()?
    };
    Ok(devices
        .map(|device| {
            device
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_else(|_| "<unknown>".into())
        })
        .collect())
}
