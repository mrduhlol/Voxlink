use crate::{lock_status, pcm::PcmResampler, set_audio_error, AudioFrame, SharedStatus};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use crossbeam_channel::{bounded, Receiver};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const SOURCE_NAME: &str = "CABLE Output (VB-Audio Virtual Cable)";
pub const RECOVERY: &str =
    "Install VB-CABLE, reboot, and make sure CABLE Input is enabled in Windows sound settings.";
const BUFFER_MS: u32 = 50;

pub fn start(
    receiver: Receiver<AudioFrame>,
    status: Arc<Mutex<SharedStatus>>,
) -> Result<JoinHandle<()>, String> {
    let (ready, setup) = bounded(1);
    let worker = thread::Builder::new()
        .name("voxlink-wasapi-writer".into())
        .spawn(move || {
            let samples = Arc::new(Mutex::new(VecDeque::new()));
            let (stream, sample_rate) = match open_stream(Arc::clone(&samples), Arc::clone(&status))
            {
                Ok(output) => output,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(Ok(())).is_err() {
                return;
            }
            write_audio(receiver, samples, &status, sample_rate);
            drop(stream);
        })
        .map_err(|error| format!("Could not start the audio output thread: {error}"))?;

    let startup = setup
        .recv()
        .unwrap_or_else(|_| Err("Windows audio initialization stopped unexpectedly.".into()));
    if let Err(error) = startup {
        let _ = worker.join();
        return Err(error);
    }
    Ok(worker)
}

fn open_stream(
    samples: Arc<Mutex<VecDeque<i16>>>,
    status: Arc<Mutex<SharedStatus>>,
) -> Result<(Stream, u32), String> {
    let device = cpal::default_host()
        .output_devices()
        .map_err(|error| format!("Could not list Windows playback devices: {error}"))?
        .find(|device| {
            device.name().is_ok_and(|name| {
                name.starts_with("CABLE Input") && name.contains("VB-Audio Virtual Cable")
            })
        })
        .ok_or("Voxlink could not find CABLE Input (VB-Audio Virtual Cable).")?;
    let supported = device
        .default_output_config()
        .map_err(|error| format!("Could not read VB-CABLE's playback format: {error}"))?;
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, samples, status),
        SampleFormat::I16 => build_stream::<i16>(&device, &config, samples, status),
        SampleFormat::I32 => build_stream::<i32>(&device, &config, samples, status),
        format => return Err(format!("Unsupported VB-CABLE playback format: {format}")),
    }
    .map_err(|error| format!("Could not open VB-CABLE playback: {error}"))?;
    stream
        .play()
        .map_err(|error| format!("Could not start VB-CABLE playback: {error}"))?;
    Ok((stream, config.sample_rate.0))
}

fn build_stream<T: SizedSample + FromSample<i16>>(
    device: &Device,
    config: &StreamConfig,
    samples: Arc<Mutex<VecDeque<i16>>>,
    status: Arc<Mutex<SharedStatus>>,
) -> Result<Stream, cpal::BuildStreamError> {
    let channels = usize::from(config.channels);
    let prefill = (config.sample_rate.0 / 100) as usize;
    let capacity = (config.sample_rate.0 * BUFFER_MS / 1000) as usize;
    let mut buffering = true;
    device.build_output_stream(
        config,
        move |output: &mut [T], _| {
            let Ok(mut samples) = samples.try_lock() else {
                output.fill(T::from_sample(0i16));
                return;
            };
            let frames = output.len() / channels;
            if buffering && samples.len() < (frames + prefill).min(capacity) {
                output.fill(T::from_sample(0i16));
                return;
            }
            buffering = samples.len() < frames;
            for frame in output.chunks_mut(channels) {
                frame.fill(T::from_sample(samples.pop_front().unwrap_or(0)));
            }
        },
        move |error| set_audio_error(&status, format!("VB-CABLE playback failed: {error}")),
        None,
    )
}

fn write_audio(
    receiver: Receiver<AudioFrame>,
    samples: Arc<Mutex<VecDeque<i16>>>,
    status: &Arc<Mutex<SharedStatus>>,
    sample_rate: u32,
) {
    let mut resampler = PcmResampler::new(sample_rate);
    let capacity = (sample_rate * BUFFER_MS / 1000) as usize;
    while let Ok(frame) = receiver.recv() {
        let pcm = resampler.convert(&frame.pcm, frame.sample_rate);
        let mut samples = samples.lock().unwrap_or_else(|p| p.into_inner());
        let incoming = pcm.len() / 2;
        let overflow = (samples.len() + incoming).saturating_sub(capacity);
        let discard = overflow.min(samples.len());
        samples.drain(..discard);
        samples.extend(
            pcm.chunks_exact(2)
                .skip(overflow - discard)
                .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]])),
        );
        drop(samples);
        if overflow > 0 {
            lock_status(status).view.audio_queue_drops += 1;
        }
    }
}
