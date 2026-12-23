use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, bail, eyre};
use flite_rs::Engine;

use device::play;
pub(super) use device::record;

const RECORD_SECONDS: u32 = 30;
const MAX_SAMPLES: usize = 16_000 * RECORD_SECONDS as usize;
const RECORD_LIMIT: Duration = Duration::from_secs(RECORD_SECONDS as u64);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_CHUNK_BYTES: usize = 320;
const CANCELLED: &str = "Audio cancelled";

fn stopped(stop: &Receiver<()>) -> Result<bool> {
    match stop.try_recv() {
        Ok(()) => Ok(true),
        Err(TryRecvError::Empty) => Ok(false),
        Err(TryRecvError::Disconnected) => bail!(CANCELLED),
    }
}

fn wait(stop: &Receiver<()>) -> Result<bool> {
    match stop.recv_timeout(POLL_INTERVAL) {
        Ok(()) => Ok(true),
        Err(RecvTimeoutError::Timeout) => Ok(false),
        Err(RecvTimeoutError::Disconnected) => bail!(CANCELLED),
    }
}

fn chunk(text: &str) -> (&str, &str) {
    let end = text.floor_char_boundary(MAX_CHUNK_BYTES);
    let split = if end == text.len() {
        end
    } else {
        text[..end]
            .rfind(char::is_whitespace)
            .filter(|&i| i > 0)
            .unwrap_or(end)
    };
    text.split_at(split)
}

pub(super) fn speak(text: String, stop: Receiver<()>) -> Result<()> {
    let engine = Engine::try_new().map_err(|error| eyre!("Failed to load voice: {error}"))?;
    let mut rest = text.trim();
    while !rest.is_empty() && !stopped(&stop)? {
        let (part, next) = chunk(rest);
        let audio = engine.synthesize(part);
        if !audio.samples.is_empty() && (stopped(&stop)? || play(audio.samples, &stop)?) {
            break;
        }
        rest = next.trim_start();
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
mod device {
    use std::mem;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::RecvTimeoutError;
    use std::sync::{Arc, Mutex};

    use maudio::audio::sample_rate::SampleRate;
    use maudio::device::DeviceOps;
    use maudio::device::device_builder::{DeviceBuilder, DeviceBuilderOps};

    use super::{
        Duration, Instant, MAX_SAMPLES, RECORD_LIMIT, Receiver, Result, bail, eyre, stopped, wait,
    };

    const PLAYBACK_DRAIN: Duration = Duration::from_millis(100);

    pub(super) fn play(samples: Vec<i16>, stop: &Receiver<()>) -> Result<bool> {
        let done = Arc::new(AtomicBool::new(false));
        let callback_done = Arc::clone(&done);
        let mut position = 0;
        let mut device = DeviceBuilder::playback()
            .i16()
            .sample_rate(SampleRate::Sr8000)
            .playback_channels(1)
            .with_callback(move |_, output| {
                let count = output.len().min(samples.len() - position);
                output[..count].copy_from_slice(&samples[position..position + count]);
                output[count..].fill(0);
                position += count;
                if position == samples.len() {
                    callback_done.store(true, Ordering::Release);
                }
            })
            .map_err(|error| eyre!("Cannot open speaker: {error}"))?;
        if stopped(stop)? {
            return Ok(true);
        }
        device
            .device_start()
            .map_err(|error| eyre!("Cannot start speaker: {error}"))?;
        while !done.load(Ordering::Acquire) {
            if wait(stop)? {
                return Ok(true);
            }
            if !device.is_started() || device.data_callback_panicked() {
                bail!("Speaker disconnected");
            }
        }
        Ok(!matches!(
            stop.recv_timeout(PLAYBACK_DRAIN),
            Err(RecvTimeoutError::Timeout)
        ))
    }

    pub(in super::super) fn record(stop: Receiver<()>, started: impl FnOnce()) -> Result<Vec<f32>> {
        if stopped(&stop)? {
            return Ok(Vec::new());
        }
        let samples = Arc::new(Mutex::new(Vec::with_capacity(MAX_SAMPLES)));
        let captured = Arc::clone(&samples);
        let mut device = DeviceBuilder::capture()
            .f32()
            .sample_rate(SampleRate::Sr16000)
            .capture_channels(1)
            .with_callback(move |_, input| {
                if let Ok(mut samples) = captured.lock() {
                    let count = input.len().min(MAX_SAMPLES - samples.len());
                    samples.extend_from_slice(&input[..count]);
                }
            })
            .map_err(|error| eyre!("Cannot open microphone: {error}"))?;
        if stopped(&stop)? {
            return Ok(Vec::new());
        }
        device
            .device_start()
            .map_err(|error| eyre!("Cannot start microphone: {error}"))?;
        let start = Instant::now();
        started();
        while start.elapsed() < RECORD_LIMIT && !wait(&stop)? {
            if !device.is_started() || device.data_callback_panicked() {
                bail!("Microphone disconnected");
            }
        }
        drop(device);
        let mut samples = samples
            .lock()
            .map_err(|_| eyre!("Microphone buffer unavailable"))?;
        Ok(mem::take(&mut *samples))
    }
}

#[cfg(target_os = "linux")]
mod device {
    use std::io::{ErrorKind, Read, Write};
    use std::process::{Child, Command, Stdio};

    use color_eyre::eyre::Context;
    use rustix::fd::AsFd;
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    use super::{Instant, MAX_SAMPLES, RECORD_LIMIT, Receiver, Result, bail, eyre, stopped, wait};

    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn nonblocking(pipe: &impl AsFd) -> Result<()> {
        fcntl_setfl(pipe, fcntl_getfl(pipe)? | OFlags::NONBLOCK)?;
        Ok(())
    }

    pub(super) fn play(samples: Vec<i16>, stop: &Receiver<()>) -> Result<bool> {
        let mut child = Process(
            Command::new("aplay")
                .args(["-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", "8000"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .wrap_err("Cannot start aplay. Install alsa-utils.")?,
        );
        let mut stdin = child
            .0
            .stdin
            .take()
            .ok_or_else(|| eyre!("aplay stdin unavailable"))?;
        nonblocking(&stdin)?;
        let bytes: Vec<_> = samples.into_iter().flat_map(i16::to_le_bytes).collect();
        let mut pending = bytes.as_slice();
        while !pending.is_empty() {
            match stdin.write(pending) {
                Ok(0) => bail!("aplay stopped accepting audio"),
                Ok(n) => pending = &pending[n..],
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if wait(stop)? {
                        return Ok(true);
                    }
                }
                Err(e) => return Err(e).wrap_err("Cannot play audio with aplay"),
            }
        }
        drop(stdin);
        while !wait(stop)? {
            if let Some(status) = child.0.try_wait()? {
                if !status.success() {
                    bail!("aplay failed: {status}");
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(in super::super) fn record(stop: Receiver<()>, started: impl FnOnce()) -> Result<Vec<f32>> {
        if stopped(&stop)? {
            return Ok(Vec::new());
        }
        let mut child = Process(
            Command::new("arecord")
                .args(["-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", "16000"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .wrap_err("Cannot start arecord. Install alsa-utils.")?,
        );
        let mut stdout = child
            .0
            .stdout
            .take()
            .ok_or_else(|| eyre!("arecord stdout unavailable"))?;
        nonblocking(&stdout)?;
        let mut bytes = vec![0; MAX_SAMPLES * 2];
        let mut used = 0;
        let mut started = Some(started);
        let start = Instant::now();
        while used < bytes.len() && start.elapsed() < RECORD_LIMIT && !stopped(&stop)? {
            match stdout.read(&mut bytes[used..]) {
                Ok(0) => bail!("arecord stopped. Check your microphone."),
                Ok(n) => {
                    if let Some(started) = started.take() {
                        started();
                    }
                    used += n;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if wait(&stop)? {
                        break;
                    }
                }
                Err(e) => return Err(e).wrap_err("Cannot read microphone"),
            }
        }
        drop(child);
        Ok(bytes[..used]
            .chunks_exact(2)
            .map(|pair| f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{Engine, MAX_CHUNK_BYTES, chunk};

    #[test]
    fn embedded_voice_synthesizes_audio() {
        let audio = Engine::new().synthesize("Hello from Maki.");
        assert_eq!(audio.sample_rate, 8000);
        assert!(audio.samples.iter().any(|&sample| sample != 0));
    }

    #[test]
    fn chunks_split_at_word_or_unicode_boundary() {
        let word = "字".repeat(MAX_CHUNK_BYTES);
        let text = format!("Hello {word}");
        assert_eq!(chunk(&text).0, "Hello");
        let (first, rest) = chunk(&word);
        assert!(!first.is_empty() && first.len() <= MAX_CHUNK_BYTES);
        assert_eq!(format!("{first}{rest}"), word);
    }
}
