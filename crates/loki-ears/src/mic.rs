//! Default microphone via cpal → mono → 16 kHz chunks on a channel.
//! The cpal stream lives on its own thread (it is not `Send` on every OS).

use crate::SAMPLE_RATE;
use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use sherpa_onnx::LinearResampler;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// Start capturing. Returns the thread and the device name.
pub fn spawn_mic(tx: Sender<Vec<f32>>, stop: Arc<AtomicBool>) -> Result<(JoinHandle<()>, String)> {
    let (ready_tx, ready_rx) = mpsc::channel::<Result<String>>();
    let t = std::thread::Builder::new().name("loki-mic".into()).spawn(move || {
        let stream = match open(tx) {
            Ok((s, name)) => {
                let _ = ready_tx.send(Ok(name));
                s
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(stream);
    })?;
    let name = ready_rx.recv().map_err(|_| anyhow!("microphone thread died"))??;
    Ok((t, name))
}

fn open(tx: Sender<Vec<f32>>) -> Result<(cpal::Stream, String)> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or_else(|| anyhow!("no microphone found"))?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "default microphone".into());
    let supported = device.default_input_config()?;
    let format = supported.sample_format();
    let config = supported.config();
    let channels = config.channels as usize;
    let resampler = if config.sample_rate as i32 != SAMPLE_RATE {
        Some(LinearResampler::create(config.sample_rate as i32, SAMPLE_RATE).ok_or_else(|| anyhow!("resampler"))?)
    } else {
        None
    };
    let push = move |mono: Vec<f32>| {
        let out = match &resampler {
            Some(r) => r.resample(&mono, false),
            None => mono,
        };
        if !out.is_empty() {
            let _ = tx.send(out);
        }
    };
    let err = |e| eprintln!("[mic] stream error: {e}");
    let stream = match format {
        SampleFormat::F32 => {
            device.build_input_stream::<f32, _, _>(config, move |data, _| push(to_mono(data, channels, |s| s)), err, None)?
        }
        SampleFormat::I16 => {
            device.build_input_stream::<i16, _, _>(config, move |data, _| push(to_mono(data, channels, |s| s as f32 / 32768.0)), err, None)?
        }
        other => bail!("unsupported microphone sample format {other:?}"),
    };
    stream.play()?;
    Ok((stream, name))
}

fn to_mono<T: Copy>(data: &[T], channels: usize, conv: impl Fn(T) -> f32) -> Vec<f32> {
    if channels <= 1 {
        return data.iter().map(|&s| conv(s)).collect();
    }
    data.chunks(channels).map(|f| f.iter().map(|&s| conv(s)).sum::<f32>() / channels as f32).collect()
}
