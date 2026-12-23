use std::io::ErrorKind;
use std::thread::available_parallelism;
use std::time::Duration;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};
use maki_providers::client_builder;
use reqwest::redirect::Policy;
use reqwest::{Error as RequestError, Response};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const MODEL_NAME: &str = "ggml-tiny.en-q5_1.bin";
const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en-q5_1.bin";
const MODEL_SIZE: usize = 32_166_155;
const MODEL_SHA256: [u8; 32] = [
    0xc7, 0x7c, 0x57, 0x66, 0xf1, 0xce, 0xf0, 0x9b, 0x6b, 0x7d, 0x47, 0xf2, 0x1b, 0x54, 0x6c, 0xbd,
    0xdd, 0x41, 0x57, 0x88, 0x6b, 0x3b, 0x5d, 0x6d, 0x4f, 0x70, 0x9e, 0x91, 0xe6, 0x6c, 0x7c, 0x2b,
];
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MIN_SAMPLES: usize = 8_000;
const MIN_RMS: f64 = 0.001;
const MAX_THREADS: i32 = 4;
const OVERSIZED: &str = "Speech model download exceeds expected size";

pub(super) struct Model(Vec<u8>);

fn matches_model(bytes: &[u8]) -> bool {
    bytes.len() == MODEL_SIZE && <[u8; 32]>::from(Sha256::digest(bytes)) == MODEL_SHA256
}

pub(super) async fn model() -> Result<Option<Model>> {
    let path = maki_storage::paths::cache_dir()?.join(MODEL_NAME);
    match File::open(&path).await {
        Ok(file) => {
            let mut bytes = Vec::with_capacity(MODEL_SIZE + 1);
            file.take((MODEL_SIZE + 1) as u64)
                .read_to_end(&mut bytes)
                .await?;
            if matches_model(&bytes) {
                return Ok(Some(Model(bytes)));
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).wrap_err("Failed to open speech model cache"),
    }

    let client = client_builder()
        .redirect(Policy::default())
        .https_only(true)
        .timeout(DOWNLOAD_TIMEOUT)
        .build()?;
    let mut response = client
        .get(MODEL_URL)
        .send()
        .await
        .and_then(Response::error_for_status)
        .map_err(RequestError::without_url)
        .wrap_err("Cannot download Whisper from Hugging Face")?;
    if response
        .content_length()
        .is_some_and(|size| size > MODEL_SIZE as u64)
    {
        bail!(OVERSIZED);
    }
    let mut bytes = Vec::with_capacity(MODEL_SIZE);
    while let Some(chunk) = response.chunk().await.map_err(RequestError::without_url)? {
        if chunk.len() > MODEL_SIZE - bytes.len() {
            bail!(OVERSIZED);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !matches_model(&bytes) {
        bail!("Speech model download failed size or SHA-256 verification");
    }
    tokio::task::spawn_blocking(move || maki_storage::atomic_write(&path, &bytes)).await??;
    Ok(None)
}

fn has_speech_energy(samples: &[f32]) -> bool {
    if samples.len() < MIN_SAMPLES || samples.iter().any(|sample| !sample.is_finite()) {
        return false;
    }
    let energy = samples
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>();
    (energy / samples.len() as f64).sqrt() >= MIN_RMS
}

pub(super) fn transcribe(model: Model, samples: &[f32]) -> Result<String> {
    if !has_speech_energy(samples) {
        bail!("Recording is silent or too short");
    }
    whisper_rs::install_logging_hooks();
    let context =
        WhisperContext::new_from_buffer_with_params(&model.0, WhisperContextParameters::default())?;
    drop(model);
    let mut state = context.create_state()?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    let threads = available_parallelism()
        .map_or(1, |count| i32::try_from(count.get()).unwrap_or(MAX_THREADS));
    params.set_n_threads(threads.min(MAX_THREADS));
    params.set_no_context(true);
    params.set_no_timestamps(true);
    params.set_language(Some("en"));
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    state.full(params, samples)?;
    let mut text = String::new();
    for segment in state.as_iter() {
        text.push_str(segment.to_str()?);
    }
    Ok(text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::{MIN_SAMPLES, MODEL_SIZE, has_speech_energy, matches_model};
    use test_case::test_case;

    #[test_case(vec![], false; "empty")]
    #[test_case(vec![0.1; MIN_SAMPLES - 1], false; "short")]
    #[test_case(vec![0.0; MIN_SAMPLES], false; "silence")]
    #[test_case(vec![f32::NAN; MIN_SAMPLES], false; "non_finite")]
    #[test_case(vec![0.1; MIN_SAMPLES], true; "audible")]
    fn energy_filter(samples: Vec<f32>, expected: bool) {
        assert_eq!(has_speech_energy(&samples), expected);
    }

    #[test]
    fn rejects_invalid_model() {
        assert!(!matches_model(&vec![0; MODEL_SIZE]));
    }
}
