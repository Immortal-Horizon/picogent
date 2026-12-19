//! Cross-platform microphone capture and speaker playback.

use crate::{AudioBuffer, AudioError};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

const CAPTURE_CHUNKS: usize = 48;
const MAX_RECORDING_SECONDS: u64 = 60;

/// Read-only information about the default input or output device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceStatus {
    pub available: bool,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub error: Option<String>,
}

/// Default microphone and speaker capability probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceProbe {
    pub input: AudioDeviceStatus,
    pub output: AudioDeviceStatus,
}

/// Checks default device presence and its default format without starting a stream.
#[must_use]
pub fn probe_default_devices() -> AudioDeviceProbe {
    let host = cpal::default_host();
    AudioDeviceProbe {
        input: probe_device(host.default_input_device(), true),
        output: probe_device(host.default_output_device(), false),
    }
}

fn probe_device(device: Option<cpal::Device>, input: bool) -> AudioDeviceStatus {
    let Some(device) = device else {
        return AudioDeviceStatus {
            available: false,
            sample_rate: None,
            channels: None,
            error: Some(if input {
                "no default microphone device is available".into()
            } else {
                "no default speaker device is available".into()
            }),
        };
    };
    let config = if input { device.default_input_config() } else { device.default_output_config() };
    match config {
        Ok(config) => AudioDeviceStatus {
            available: true,
            sample_rate: Some(config.sample_rate()),
            channels: Some(config.channels()),
            error: None,
        },
        Err(error) => AudioDeviceStatus {
            available: false,
            sample_rate: None,
            channels: None,
            error: Some(error.to_string()),
        },
    }
}

/// An active microphone capture. Drain it regularly while recording to avoid
/// overflowing the bounded callback queue.
pub struct AudioCapture {
    stream: Option<Stream>,
    chunks: Receiver<Vec<f32>>,
    sample_rate: u32,
    samples: Vec<f32>,
    overflowed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
}

impl AudioCapture {
    /// Opens the default input device and starts recording mono samples.
    ///
    /// # Errors
    ///
    /// Returns an error when the host has no input device or cannot start a stream.
    pub fn start_default() -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let device = host.default_input_device().ok_or(AudioError::DeviceUnavailable)?;
        let supported = device.default_input_config().map_err(stream_error)?;
        let sample_rate = supported.sample_rate();
        let channels = supported.channels();
        let config = supported.config();
        let format = supported.sample_format();
        let (sender, chunks) = mpsc::sync_channel(CAPTURE_CHUNKS);
        let overflowed = Arc::new(AtomicBool::new(false));
        let callback_failed = Arc::new(AtomicBool::new(false));
        let stream = build_input(
            &device,
            config,
            format,
            channels,
            sender,
            Arc::clone(&overflowed),
            Arc::clone(&callback_failed),
        )?;
        stream.play().map_err(stream_error)?;
        Ok(Self {
            stream: Some(stream),
            chunks,
            sample_rate,
            samples: Vec::new(),
            overflowed,
            callback_failed,
        })
    }

    /// Drains captured audio into this recording buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the callback queue overflowed, the device failed, or
    /// the recording exceeded the 60-second bound.
    pub fn drain(&mut self) -> Result<(), AudioError> {
        let _ = self.read_pending_audio(true)?;
        Ok(())
    }

    /// Moves newly captured samples into a short buffer without retaining a
    /// complete recording.
    pub fn take_pending_audio(&mut self) -> Result<Option<AudioBuffer>, AudioError> {
        self.read_pending_audio(false)
    }

    fn read_pending_audio(
        &mut self,
        keep_history: bool,
    ) -> Result<Option<AudioBuffer>, AudioError> {
        if self.overflowed.load(Ordering::Relaxed) {
            return Err(AudioError::CaptureOverflowed);
        }
        if self.callback_failed.load(Ordering::Relaxed) {
            return Err(AudioError::StreamFailed);
        }
        let mut pending = Vec::new();
        while let Ok(chunk) = self.chunks.try_recv() {
            let limit = self.sample_rate as usize * MAX_RECORDING_SECONDS as usize;
            let retained = if keep_history { self.samples.len() } else { pending.len() };
            if retained.saturating_add(chunk.len()) > limit {
                return Err(AudioError::RecordingTooLong);
            }
            if keep_history {
                self.samples.extend_from_slice(&chunk);
            } else {
                pending.extend_from_slice(&chunk);
            }
        }
        if keep_history {
            return Ok(None);
        }
        if pending.is_empty() {
            return Ok(None);
        }
        AudioBuffer::new(self.sample_rate, Arc::<[f32]>::from(pending)).map(Some)
    }

    /// Stops capture and returns the completed audio.
    ///
    /// # Errors
    ///
    /// Returns an error if capture failed, overflowed, exceeded its duration
    /// limit, or produced no samples.
    pub fn finish(mut self) -> Result<AudioBuffer, AudioError> {
        drop(self.stream.take());
        self.drain()?;
        if self.samples.is_empty() {
            return Err(AudioError::EmptyRecording);
        }
        AudioBuffer::new(self.sample_rate, Arc::<[f32]>::from(self.samples))
    }
}

/// An active output stream. Dropping it stops playback immediately.
pub struct AudioPlayback {
    stream: Option<Stream>,
    finished: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
    started: Instant,
    playback_duration: Duration,
}

impl AudioPlayback {
    /// Plays mono audio through the default output device.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no output device or the stream cannot start.
    pub fn start_default(audio: &AudioBuffer) -> Result<Self, AudioError> {
        if audio.is_empty() {
            return Err(AudioError::EmptyRecording);
        }
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(AudioError::DeviceUnavailable)?;
        let supported = device.default_output_config().map_err(stream_error)?;
        let channels = usize::from(supported.channels());
        let output_rate = supported.sample_rate();
        let audio = audio
            .resample_to(output_rate)
            .map_err(|_| AudioError::InvalidSampleRate(output_rate))?;
        let playback_duration = Duration::from_secs_f64(audio.duration_seconds());
        let samples = audio.shared_samples();
        let config = supported.config();
        let format = supported.sample_format();
        let finished = Arc::new(AtomicBool::new(false));
        let callback_failed = Arc::new(AtomicBool::new(false));
        let stream = build_output(
            &device,
            config,
            format,
            channels,
            samples,
            Arc::clone(&finished),
            Arc::clone(&callback_failed),
        )?;
        stream.play().map_err(stream_error)?;
        Ok(Self {
            stream: Some(stream),
            finished,
            callback_failed,
            started: Instant::now(),
            playback_duration,
        })
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.callback_failed.load(Ordering::Relaxed)
            || (self.finished.load(Ordering::Relaxed)
                && self.started.elapsed() >= self.playback_duration + Duration::from_millis(250))
    }

    pub fn stop(&mut self) {
        drop(self.stream.take());
        self.finished.store(true, Ordering::Relaxed);
    }
}

fn build_input(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    channels: u16,
    sender: SyncSender<Vec<f32>>,
    overflowed: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let error_callback = move |_| callback_failed.store(true, Ordering::Relaxed);
    let stream = match format {
        SampleFormat::I8 => {
            input_stream::<i8>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::I16 => {
            input_stream::<i16>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::I32 => {
            input_stream::<i32>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::I64 => {
            input_stream::<i64>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::U8 => {
            input_stream::<u8>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::U16 => {
            input_stream::<u16>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::U32 => {
            input_stream::<u32>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::U64 => {
            input_stream::<u64>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::F32 => {
            input_stream::<f32>(device, config, channels, sender, overflowed, error_callback)
        }
        SampleFormat::F64 => {
            input_stream::<f64>(device, config, channels, sender, overflowed, error_callback)
        }
        _ => return Err(AudioError::UnsupportedSampleFormat(format.to_string())),
    }?;
    Ok(stream)
}

fn input_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: u16,
    sender: SyncSender<Vec<f32>>,
    overflowed: Arc<AtomicBool>,
    error_callback: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, AudioError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channel_count = usize::from(channels);
    if channel_count == 0 {
        return Err(AudioError::InvalidChannelCount);
    }
    device
        .build_input_stream::<T, _, _>(
            config,
            move |input, _| {
                let mut mono = Vec::with_capacity(input.len() / channel_count);
                for frame in input.chunks(channel_count) {
                    let total = frame.iter().copied().map(f32::from_sample).sum::<f32>();
                    mono.push(total / channel_count as f32);
                }
                if matches!(sender.try_send(mono), Err(TrySendError::Full(_))) {
                    overflowed.store(true, Ordering::Relaxed);
                }
            },
            error_callback,
            None,
        )
        .map_err(stream_error)
}

fn build_output(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    channels: usize,
    samples: Arc<[f32]>,
    finished: Arc<AtomicBool>,
    callback_failed: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let error_callback = move |_| callback_failed.store(true, Ordering::Relaxed);
    let stream = match format {
        SampleFormat::I8 => output_stream::<i8>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::I16 => output_stream::<i16>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::I32 => output_stream::<i32>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::I64 => output_stream::<i64>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::U8 => output_stream::<u8>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::U16 => output_stream::<u16>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::U32 => output_stream::<u32>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::U64 => output_stream::<u64>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::F32 => output_stream::<f32>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        SampleFormat::F64 => output_stream::<f64>(
            device,
            config,
            channels,
            Arc::clone(&samples),
            Arc::clone(&finished),
            error_callback,
        ),
        _ => return Err(AudioError::UnsupportedSampleFormat(format.to_string())),
    }?;
    Ok(stream)
}

fn output_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    samples: Arc<[f32]>,
    finished: Arc<AtomicBool>,
    error_callback: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, AudioError>
where
    T: SizedSample + FromSample<f32>,
{
    if channels == 0 {
        return Err(AudioError::InvalidChannelCount);
    }
    let mut cursor = 0usize;
    device
        .build_output_stream::<T, _, _>(
            config,
            move |output, _| {
                for frame in output.chunks_mut(channels) {
                    let sample = samples.get(cursor).copied().unwrap_or(0.0);
                    for channel in frame {
                        *channel = T::from_sample(sample);
                    }
                    if cursor < samples.len() {
                        cursor += 1;
                    }
                }
                if cursor >= samples.len() {
                    finished.store(true, Ordering::Relaxed);
                }
            },
            error_callback,
            None,
        )
        .map_err(stream_error)
}

fn stream_error(error: impl std::fmt::Display) -> AudioError {
    AudioError::Stream(error.to_string())
}
