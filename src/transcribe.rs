//! Voice-note transcription on this computer, with whisper.cpp.
//!
//! Nothing leaves the machine: the audio is decoded and transcribed
//! locally. The one download is the model itself — the multilingual
//! Whisper base model, quantized, about 60 MB — fetched once from
//! Hugging Face the first time a transcript is asked for and kept in
//! the cache. It hears Indonesian, English, Mandarin and the other
//! languages Whisper knows, detecting which one is spoken. A base
//! model mishears names and fast or noisy speech; the transcript is a
//! reading aid, not a record.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::translate::Translated;

const MODEL_NAME: &str = "ggml-base-q5_1.bin";
const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin";
/// The quantized base model is about 60 MB; anything far smaller is a
/// truncated or wrong download.
const MODEL_MIN_BYTES: u64 = 40 * 1024 * 1024;

/// Transcribes the voice note at `audio`, downloading the model into
/// `cache` first when it is not there yet. `None` on any failure.
pub async fn transcribe(cache: &Path, audio: &Path) -> Option<Translated> {
    let model = ensure_model(cache).await?;
    let bytes = tokio::fs::read(audio).await.ok()?;
    tokio::task::spawn_blocking(move || run(&model, &bytes))
        .await
        .ok()
        .flatten()
}

async fn ensure_model(cache: &Path) -> Option<PathBuf> {
    let dir = cache.join("whisper");
    let model = dir.join(MODEL_NAME);
    if tokio::fs::metadata(&model)
        .await
        .is_ok_and(|meta| meta.len() >= MODEL_MIN_BYTES)
    {
        return Some(model);
    }
    tokio::fs::create_dir_all(&dir).await.ok()?;
    crate::proxy::https_ready();
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("WAThunder/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(600))
        .no_proxy();
    if let Some(proxy) = crate::proxy::from_settings()
        .map(|proxy| proxy.url().to_owned())
        .or_else(|| crate::proxy::from_env("huggingface.co").map(|p| p.url().to_owned()))
    {
        let proxy = proxy
            .strip_prefix("socks5://")
            .map(|rest| format!("socks5h://{rest}"))
            .unwrap_or(proxy);
        builder = builder.proxy(reqwest::Proxy::all(proxy).ok()?);
    }
    let client = builder.build().ok()?;
    let mut response = client.get(MODEL_URL).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let part = dir.join(format!("{MODEL_NAME}.part"));
    let mut file = tokio::fs::File::create(&part).await.ok()?;
    let mut written: u64 = 0;
    while let Some(chunk) = response.chunk().await.ok()? {
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .ok()?;
        written += chunk.len() as u64;
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await.ok()?;
    drop(file);
    if written < MODEL_MIN_BYTES {
        let _ = tokio::fs::remove_file(&part).await;
        return None;
    }
    tokio::fs::rename(&part, &model).await.ok()?;
    Some(model)
}

/// Decodes the OGG/Opus voice note and runs Whisper over it.
fn run(model: &Path, bytes: &[u8]) -> Option<Translated> {
    let samples = crate::voice::decode(bytes).ok()?;
    // 48 kHz mono to the 16 kHz Whisper hears, averaging each three.
    let pcm: Vec<f32> = samples
        .chunks_exact(3)
        .map(|three| (three[0] + three[1] + three[2]) / 3.0)
        .collect();
    if pcm.len() < 1600 {
        return None;
    }
    let context = whisper_rs::WhisperContext::new_with_params(
        model.to_str()?,
        whisper_rs::WhisperContextParameters::default(),
    )
    .ok()?;
    let mut state = context.create_state().ok()?;
    let mut params =
        whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 1 });
    // Detect the spoken language (Indonesian, English, Mandarin, …).
    params.set_language(Some("auto"));
    params.set_translate(false);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_suppress_blank(true);
    let threads = std::thread::available_parallelism()
        .map(|cores| cores.get().min(4))
        .unwrap_or(2);
    params.set_n_threads(threads as i32);
    state.full(params, &pcm).ok()?;
    let mut text = String::new();
    for index in 0..state.full_n_segments() {
        if let Some(segment) = state.get_segment(index)
            && let Ok(words) = segment.to_str_lossy()
        {
            text.push_str(words.trim());
            text.push(' ');
        }
    }
    let text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    Some(Translated { text, source: None })
}
