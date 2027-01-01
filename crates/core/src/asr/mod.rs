mod cloud;
pub mod stream;

use crate::audio;
use crate::events::{CaptionEvent, CaptionWord, EventSink, ModelKind, SharedSink, Track, UiEvent};
use crate::paths::Paths;
use crate::translate::live::{self, TranslateQueue};
use futures_util::StreamExt;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use stream::{StreamState, Word};
use tokio::runtime::Handle;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const WHISPER_SIZES: [&str; 4] = ["tiny", "base", "small", "medium"];
const TARGET_SAMPLE_RATE: u32 = 16_000;
/// Local models are fast (tens to a few hundred ms per window on a GPU), so we
/// show a first caption as soon as there is this much audio and then refresh
/// it every `LOCAL_STEP_SECONDS` of new audio over a rolling window. (The old
/// design waited to fill a whole 3 s window and then fired every 1.5 s, which
/// added 2-4.5 s of avoidable delay.)
const LOCAL_MIN_SECONDS: f32 = 1.0;
const LOCAL_STEP_SECONDS: f32 = 0.4;
/// Cloud ASR costs money per second of audio sent and has network latency, so it
/// runs less often and on shorter windows.
const CLOUD_MIN_SECONDS: f32 = 1.5;
const CLOUD_STEP_SECONDS: f32 = 2.0;
/// Longest stretch of uninterrupted speech that is transcribed as one piece.
const LOCAL_WINDOW_SECONDS: f32 = 12.0;
const CLOUD_WINDOW_SECONDS: f32 = 8.0;
/// After this much silence the last sentence is taken as finished.
const SILENCE_FINISH_SECONDS: f32 = 1.2;
/// A caption is cleared once this much trailing audio is silent: long enough to
/// finish reading the last line and its translation.
const SILENCE_HOLD_SECONDS: f32 = 4.0;
/// How often the worker checks for new audio.
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Level-meter events are emitted at most this often.
const LEVEL_INTERVAL: Duration = Duration::from_millis(100);
const SILENCE_RMS_THRESHOLD: f32 = 0.004;
/// Once words were committed, the next pass needs a little audio: Whisper is
/// unreliable on windows much shorter than this and drops words.
const MIN_AFTER_COMMIT_SECONDS: f32 = 0.8;
/// Hard cap on buffered audio if recognition ever falls far behind.
const MAX_AUDIO_SECONDS: f32 = 20.0;
/// Segments Whisper is this sure contain no speech are discarded (it tends to
/// hallucinate text on silence/noise).
const NO_SPEECH_THRESHOLD: f32 = 0.6;
/// Cap on whisper.cpp threads: beyond this, per-thread scheduling overhead
/// outweighs the gains on the short (few-second) windows we transcribe.
const MAX_WHISPER_THREADS: i32 = 8;

pub enum AsrConfig {
    Local(PathBuf),
    Cloud(String),
}

pub struct CaptioningHandle {
    stop_flag: Arc<AtomicBool>,
    capture: Option<audio::CaptureHandle>,
    worker: Option<thread::JoinHandle<()>>,
    translate_worker: Option<thread::JoinHandle<()>>,
}

impl CaptioningHandle {
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(c) = self.capture.take() {
            c.stop();
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        if let Some(w) = self.translate_worker.take() {
            let _ = w.join();
        }
    }
}

fn validate_size(size: &str) -> Result<&str, String> {
    if WHISPER_SIZES.contains(&size) {
        Ok(size)
    } else {
        Err(format!("unknown whisper model size '{size}'"))
    }
}

fn model_filename(size: &str) -> String {
    format!("ggml-{size}.bin")
}

fn model_url(size: &str) -> String {
    format!(
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}",
        model_filename(size)
    )
}

fn model_path(paths: &Paths, size: &str) -> PathBuf {
    paths.whisper_model_file(size)
}

/// Info about a Whisper model size: whether it's downloaded and its size on disk.
pub struct WhisperModelInfo {
    pub size: String,
    pub downloaded: bool,
    pub bytes_on_disk: u64,
}

pub fn list_whisper_models(paths: &Paths) -> Result<Vec<WhisperModelInfo>, String> {
    WHISPER_SIZES
        .iter()
        .map(|&size| {
            let path = model_path(paths, size);
            let (downloaded, bytes_on_disk) = match fs::metadata(&path) {
                Ok(meta) => (true, meta.len()),
                Err(_) => (false, 0),
            };
            Ok(WhisperModelInfo {
                size: size.to_string(),
                downloaded,
                bytes_on_disk,
            })
        })
        .collect()
}

pub fn delete_whisper_model(paths: &Paths, size: &str) -> Result<(), String> {
    let path = model_path(paths, validate_size(size)?);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Downloads the given Whisper model size on first use, emitting
/// `ModelProgress` events (0.0-1.0) as it streams.
pub async fn ensure_model_downloaded(
    paths: &Paths,
    sink: &dyn EventSink,
    size: &str,
) -> Result<PathBuf, String> {
    let size = validate_size(size)?.to_string();
    let path = model_path(paths, &size);
    if path.exists() {
        return Ok(path);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let response = reqwest::get(model_url(&size))
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("model download failed: HTTP {}", response.status()));
    }
    let total = response.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let tmp_path = path.with_extension("part");
    let mut file = fs::File::create(&tmp_path).map_err(|e| e.to_string())?;

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;
        let progress = if total > 0 {
            downloaded as f64 / total as f64
        } else {
            0.0
        };
        sink.emit(UiEvent::ModelProgress {
            kind: ModelKind::Whisper,
            id: size.clone(),
            progress,
        });
    }
    drop(file);
    fs::rename(&tmp_path, &path).map_err(|e| e.to_string())?;
    sink.emit(UiEvent::ModelProgress {
        kind: ModelKind::Whisper,
        id: size.clone(),
        progress: 1.0,
    });
    Ok(path)
}

pub fn start_captioning(
    sink: SharedSink,
    rt: Handle,
    asr_config: AsrConfig,
    language: String,
    translation: Option<live::Backend>,
    audio_source: String,
) -> Result<CaptioningHandle, String> {
    let whisper_ctx = match &asr_config {
        AsrConfig::Local(model_path) => Some(
            WhisperContext::new_with_params(
                model_path.to_str().ok_or("invalid model path")?,
                WhisperContextParameters::default(),
            )
            .map_err(|e| format!("failed to load whisper model: {e}"))?,
        ),
        AsrConfig::Cloud(_) => None,
    };
    let cloud_asr_key = match asr_config {
        AsrConfig::Cloud(key) => Some(key),
        AsrConfig::Local(_) => None,
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let buffer: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let buffer_capture = buffer.clone();
    let level: Arc<Mutex<f32>> = Arc::new(Mutex::new(0.0));
    let level_capture = level.clone();

    let capture =
        audio::start_capture_stream(&audio_source, move |data, sample_rate, channels| {
            let mono = audio::downmix(data, channels);
            if let Ok(mut l) = level_capture.lock() {
                *l = audio::rms(&mono);
            }
            let resampled = audio::resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
            if let Ok(mut buf) = buffer_capture.lock() {
                buf.extend_from_slice(&resampled);
            }
        })?;

    let (queue, translate_worker) = translation
        .and_then(|backend| live::spawn(sink.clone(), rt.clone(), stop_flag.clone(), backend))
        .unzip();

    let stop_worker = stop_flag.clone();
    let worker = thread::Builder::new()
        .name("unicaptions-asr".into())
        .spawn(move || {
            let captioner = |cadence| Captioner::new(sink, queue, &language, cadence);
            match (whisper_ctx, cloud_asr_key) {
                (Some(ctx), _) => match ctx.create_state() {
                    Ok(mut state) => {
                        // The first inference on a GPU backend compiles its compute
                        // pipelines, which can take ~2 s. Pay that now, on silence, so
                        // the first real caption is not delayed by it (audio keeps
                        // buffering meanwhile).
                        let silence = vec![0.0f32; TARGET_SAMPLE_RATE as usize];
                        let _ = transcribe_local(&mut state, &silence, &language);
                        captioner(LOCAL_CADENCE).run(
                            &buffer,
                            &level,
                            &stop_worker,
                            |audio, language| transcribe_words(&mut state, audio, language),
                        );
                    }
                    Err(e) => eprintln!("failed to create whisper state: {e}"),
                },
                (None, Some(key)) => captioner(CLOUD_CADENCE).run(
                    &buffer,
                    &level,
                    &stop_worker,
                    |audio, language| {
                        let wav = audio::encode_wav_pcm16(audio, TARGET_SAMPLE_RATE);
                        let t = rt.block_on(cloud::transcribe(&key, wav, language))?;
                        let words = if is_annotation(&t.text) {
                            Vec::new()
                        } else {
                            untimed_words(&t.text)
                        };
                        Ok(Transcription {
                            words,
                            detected_lang: t.language.map(str::to_string),
                        })
                    },
                ),
                (None, None) => {}
            }
        })
        .map_err(|e| e.to_string())?;

    Ok(CaptioningHandle {
        stop_flag,
        capture: Some(capture),
        worker: Some(worker),
        translate_worker,
    })
}

fn transcribe_local(
    state: &mut whisper_rs::WhisperState,
    chunk: &[f32],
    language: &str,
) -> Result<String, String> {
    let n_threads = thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(4)
        .min(MAX_WHISPER_THREADS);

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_print_progress(false);
    params.set_print_special(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_n_threads(n_threads);
    // Each call transcribes one fixed-length window in isolation, so there's
    // no benefit to whisper.cpp's multi-segment splitting/timestamping work.
    params.set_single_segment(true);
    // whisper-rs defaults to English, so "auto" must be asked for explicitly.
    params.set_language(if language == "auto" {
        None
    } else {
        Some(language)
    });

    state.full(params, chunk).map_err(|e| e.to_string())?;

    let num_segments = state.full_n_segments();
    let mut text = String::new();
    for i in 0..num_segments {
        if let Some(seg) = state.get_segment(i) {
            if let Ok(s) = seg.to_str() {
                text.push_str(s);
            }
        }
    }
    Ok(text)
}

/// One-shot transcription of 16 kHz mono samples with a local Whisper model.
/// Handy for tests and tooling; live captioning uses a streaming loop instead.
pub fn transcribe_samples(
    model_path: &std::path::Path,
    samples_16k: &[f32],
    language: &str,
) -> Result<String, String> {
    let ctx = WhisperContext::new_with_params(
        model_path.to_str().ok_or("invalid model path")?,
        WhisperContextParameters::default(),
    )
    .map_err(|e| format!("failed to load whisper model: {e}"))?;
    let mut state = ctx.create_state().map_err(|e| e.to_string())?;
    transcribe_local(&mut state, samples_16k, language)
}

struct Transcription {
    words: Vec<Word>,
    /// Language Whisper detected (only meaningful when asked to auto-detect).
    detected_lang: Option<String>,
}

fn is_special_token(text: &str) -> bool {
    text.starts_with("[_") || text.starts_with("<|")
}

/// `[MUSIC]`, `(applause)` and similar non-speech annotations.
fn is_annotation(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with('[') && t.ends_with(']')) || (t.starts_with('(') && t.ends_with(')'))
}

/// Groups Whisper tokens into words with timings (centisecond token times).
fn group_tokens(tokens: &[(String, f32, f32)]) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for (text, t0, t1) in tokens {
        let starts_word = text.starts_with(' ')
            || words.is_empty()
            || text.chars().next().is_some_and(stream::is_cjk);
        let piece = text.trim();
        if piece.is_empty() {
            continue;
        }
        if starts_word {
            words.push(Word {
                text: piece.to_string(),
                t0: *t0,
                t1: *t1,
            });
        } else if let Some(last) = words.last_mut() {
            last.text.push_str(piece);
            last.t1 = last.t1.max(*t1);
        }
    }
    words
}

/// Like [`transcribe_local`], but returns timed words and the detected language.
fn transcribe_words(
    state: &mut whisper_rs::WhisperState,
    chunk: &[f32],
    language: &str,
) -> Result<Transcription, String> {
    let n_threads = thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(4)
        .min(MAX_WHISPER_THREADS);

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_print_progress(false);
    params.set_print_special(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_n_threads(n_threads);
    params.set_single_segment(true);
    // We feed the whole uncommitted window every time, so earlier text must not
    // be carried over as a prompt (that makes the output repeat/drift).
    params.set_no_context(true);
    params.set_token_timestamps(true);
    // whisper-rs defaults to English, so "auto" must be asked for explicitly.
    params.set_language(if language == "auto" {
        None
    } else {
        Some(language)
    });

    state.full(params, chunk).map_err(|e| e.to_string())?;

    let mut tokens: Vec<(String, f32, f32)> = Vec::new();
    for i in 0..state.full_n_segments() {
        let Some(seg) = state.get_segment(i) else {
            continue;
        };
        if seg.no_speech_probability() > NO_SPEECH_THRESHOLD {
            continue;
        }
        for t in 0..seg.n_tokens() {
            let Some(tok) = seg.get_token(t) else {
                continue;
            };
            let Ok(text) = tok.to_str_lossy() else {
                continue;
            };
            if is_special_token(&text) {
                continue;
            }
            let d = tok.token_data();
            tokens.push((text.into_owned(), d.t0 as f32 / 100.0, d.t1 as f32 / 100.0));
        }
    }

    let mut words = group_tokens(&tokens);
    let joined = words
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if is_annotation(&joined) {
        words.clear();
    }

    let detected_lang = if language == "auto" {
        whisper_rs::get_lang_str(state.full_lang_id_from_state()).map(str::to_string)
    } else {
        None
    };
    Ok(Transcription {
        words,
        detected_lang,
    })
}

/// With "auto" language, detection on short windows flips between similar
/// languages and garbles the text. Lock onto a language once two consecutive
/// detections agree, until the utterance ends.
struct LanguageLock {
    auto: bool,
    configured: String,
    candidate: Option<(String, u32)>,
    locked: Option<String>,
}

impl LanguageLock {
    fn new(configured: &str) -> Self {
        Self {
            auto: configured == "auto",
            configured: configured.to_string(),
            candidate: None,
            locked: None,
        }
    }

    /// Language to pass to Whisper for the next pass.
    fn current(&self) -> &str {
        if !self.auto {
            &self.configured
        } else {
            self.locked.as_deref().unwrap_or("auto")
        }
    }

    fn observe(&mut self, detected: Option<String>, had_words: bool) {
        if !self.auto || self.locked.is_some() || !had_words {
            return;
        }
        let Some(lang) = detected else {
            return;
        };
        let count = match &self.candidate {
            Some((c, n)) if *c == lang => n + 1,
            _ => 1,
        };
        if count >= 2 {
            self.locked = Some(lang);
            self.candidate = None;
        } else {
            self.candidate = Some((lang, count));
        }
    }

    /// The spoken language if it is known: the setting, or the locked detection.
    fn effective(&self) -> Option<String> {
        if self.auto {
            self.locked.clone()
        } else {
            Some(self.configured.clone())
        }
    }

    /// The best guess of the spoken language, even if it is not certain yet.
    fn guess(&self) -> Option<&str> {
        match (&self.locked, &self.candidate) {
            (Some(lang), _) | (None, Some((lang, _))) => Some(lang),
            _ => (!self.auto).then_some(self.configured.as_str()),
        }
    }

    /// A new utterance may be in a different language.
    fn reset_utterance(&mut self) {
        self.locked = None;
        self.candidate = None;
    }
}

/// Tracks how long the input has been silent, in real time. This must not be
/// derived from the (trimmed) recognition buffer, which after a commit may hold
/// only a short gap between two words.
#[derive(Default)]
struct SilenceTracker {
    trailing: usize,
}

impl SilenceTracker {
    fn push(&mut self, samples: &[f32], threshold: f32) {
        if samples.is_empty() {
            return;
        }
        if audio::rms(samples) < threshold {
            self.trailing += samples.len();
        } else {
            self.trailing = 0;
        }
    }

    fn silent_for(&self, samples: usize) -> bool {
        self.trailing >= samples
    }
}

/// If `audio` ends in silence lasting at least `min_secs`, returns the time
/// (seconds from the start of `audio`) where that silence began. "Silent" is
/// relative to the loudness of the window, so a noisy room still has pauses.
fn trailing_silence_start(audio: &[f32], min_secs: f32) -> Option<f32> {
    const FRAME: usize = 320; // 20 ms
    let sr = TARGET_SAMPLE_RATE as f32;
    let min_frames = (min_secs * sr / FRAME as f32).ceil() as usize;
    if audio.is_empty() || audio.len() < min_frames * FRAME {
        return None;
    }
    let threshold = (audio::rms(audio) * 0.15).clamp(0.003, 0.012);
    let frames: Vec<&[f32]> = audio.chunks(FRAME).collect();
    let silent = frames
        .iter()
        .rev()
        .take_while(|f| audio::rms(f) < threshold)
        .count();
    if silent < min_frames {
        return None;
    }
    let start_sample: usize = frames[..frames.len() - silent]
        .iter()
        .map(|f| f.len())
        .sum();
    Some(start_sample as f32 / sr)
}

/// When to run the recogniser, in seconds of audio.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cadence {
    /// Needed before the first pass of an utterance.
    min_secs: f32,
    /// New audio needed between two passes.
    step_secs: f32,
    max_window_secs: f32,
}

const LOCAL_CADENCE: Cadence = Cadence {
    min_secs: LOCAL_MIN_SECONDS,
    step_secs: LOCAL_STEP_SECONDS,
    max_window_secs: LOCAL_WINDOW_SECONDS,
};
const CLOUD_CADENCE: Cadence = Cadence {
    min_secs: CLOUD_MIN_SECONDS,
    step_secs: CLOUD_STEP_SECONDS,
    max_window_secs: CLOUD_WINDOW_SECONDS,
};

impl Cadence {
    /// `buffered` samples are available, `new_since_last` of them arrived since
    /// the previous run; `first`: nothing was recognised yet.
    fn ready(&self, buffered: usize, new_since_last: usize, first: bool) -> bool {
        let min = if first {
            self.min_secs
        } else {
            MIN_AFTER_COMMIT_SECONDS
        };
        buffered >= seconds(min) && new_since_last >= seconds(self.step_secs)
    }
}

/// Is any 100 ms frame louder than `threshold`?
fn has_speech(samples: &[f32], threshold: f32) -> bool {
    const FRAME: usize = (TARGET_SAMPLE_RATE as usize) / 10;
    samples.chunks(FRAME).any(|f| audio::rms(f) >= threshold)
}

/// Buffered audio plus everything needed to turn it into captions. Both
/// recognisers (local Whisper and the cloud API) share it and only differ in the
/// `recognize` function and the cadence.
struct Captioner {
    sink: SharedSink,
    queue: Option<Arc<TranslateQueue>>,
    cadence: Cadence,
    audio: Vec<f32>,
    new_since: usize,
    silence: SilenceTracker,
    stream: StreamState,
    lang: LanguageLock,
    /// When the current utterance started; see [`CaptionEvent::Append`].
    session: u128,
    /// Words were shown since the last clear.
    showing: bool,
    /// Words were shown since the translator was last told to finish.
    unfinished: bool,
}

impl Captioner {
    fn new(
        sink: SharedSink,
        queue: Option<Arc<TranslateQueue>>,
        language: &str,
        cadence: Cadence,
    ) -> Self {
        Self {
            sink,
            queue,
            cadence,
            audio: Vec::new(),
            new_since: 0,
            silence: SilenceTracker::default(),
            stream: StreamState::new(cadence.max_window_secs),
            lang: LanguageLock::new(language),
            session: now_ms(),
            showing: false,
            unfinished: false,
        }
    }

    fn show(&mut self, words: Vec<CaptionWord>) {
        if words.is_empty() {
            return;
        }
        self.showing = true;
        self.unfinished = true;
        if let Some(queue) = &self.queue {
            queue.push(&words, self.session, self.lang.effective().as_deref());
        }
        self.sink.emit(UiEvent::Caption(CaptionEvent::Append {
            track: Track::Original,
            session: self.session,
            words,
        }));
    }

    /// The speaker paused: nothing more will be added to the sentence.
    fn finish_translation(&mut self) {
        if std::mem::take(&mut self.unfinished) {
            if let Some(queue) = &self.queue {
                queue.finish(self.lang.guess());
            }
        }
    }

    /// Ends the utterance and empties the overlay.
    fn clear(&mut self) {
        self.session = now_ms();
        if std::mem::take(&mut self.showing) {
            if let Some(queue) = &self.queue {
                queue.clear();
            }
            self.sink
                .emit(UiEvent::Caption(CaptionEvent::Clear { at: self.session }));
        }
        self.unfinished = false;
        self.stream.reset();
        self.lang.reset_utterance();
        self.audio.clear();
        self.new_since = 0;
    }

    fn keep_last(&mut self, secs: f32) {
        let keep = seconds(secs);
        if self.audio.len() > keep {
            self.cut(self.audio.len() - keep);
        }
    }

    fn cut(&mut self, samples: usize) {
        self.audio.drain(..samples);
        self.stream.cut(samples as f32 / TARGET_SAMPLE_RATE as f32);
    }

    /// Takes newly captured audio and runs the recogniser if it is time to.
    fn feed(
        &mut self,
        samples: &mut Vec<f32>,
        recognize: impl FnOnce(&[f32], &str) -> Result<Transcription, String>,
    ) {
        self.silence.push(samples, SILENCE_RMS_THRESHOLD);
        self.new_since += samples.len();
        self.audio.append(samples);
        if self.audio.len() > seconds(MAX_AUDIO_SECONDS) {
            self.keep_last(MAX_AUDIO_SECONDS);
        }

        // Idle (no caption in progress) and nothing but silence buffered: keep a
        // short lead-in so the first word is not clipped, but do not accumulate.
        if self.stream.is_empty() && !has_speech(&self.audio, SILENCE_RMS_THRESHOLD) {
            self.keep_last(0.5);
            self.new_since = 0;
            return;
        }

        // (Silence is measured in real time, not on the trimmed buffer.)
        if self.silence.silent_for(seconds(SILENCE_FINISH_SECONDS)) {
            self.finish_translation();
        }
        if !self.stream.is_empty() && self.silence.silent_for(seconds(SILENCE_HOLD_SECONDS)) {
            self.clear();
            return;
        }

        if !self
            .cadence
            .ready(self.audio.len(), self.new_since, self.stream.is_empty())
        {
            return;
        }
        self.new_since = 0;

        // Nothing but silence is buffered (everything before it is already shown):
        // there is nothing to transcribe, and Whisper invents words on silence.
        let trailing = trailing_silence_start(&self.audio, stream::PAUSE_SECS);
        if trailing.is_some_and(|start| start < 0.05) {
            self.keep_last(0.3); // lead-in for the next word
            return;
        }

        let result = match recognize(&self.audio, self.lang.current()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("speech recognition error: {e}");
                return;
            }
        };
        self.lang
            .observe(result.detected_lang, !result.words.is_empty());

        let audio_secs = self.audio.len() as f32 / TARGET_SAMPLE_RATE as f32;
        let update = self.stream.update(result.words, audio_secs, trailing);
        self.show(update.new_words);
        if trailing.is_some() && self.stream.sentence_ended() {
            self.finish_translation();
        }
        if let Some(secs) = update.cut_secs {
            let samples = match trailing {
                Some(_) => seconds(secs).min(self.audio.len()),
                None => quietest_near(&self.audio, secs),
            };
            self.cut(samples);
        }
    }

    /// Feeds captured audio until told to stop.
    fn run(
        mut self,
        buffer: &Mutex<Vec<f32>>,
        level: &Mutex<f32>,
        stop_flag: &AtomicBool,
        mut recognize: impl FnMut(&[f32], &str) -> Result<Transcription, String>,
    ) {
        let mut last_level_emit = std::time::Instant::now();
        while !stop_flag.load(Ordering::SeqCst) {
            thread::sleep(POLL_INTERVAL);
            if last_level_emit.elapsed() >= LEVEL_INTERVAL {
                last_level_emit = std::time::Instant::now();
                if let Ok(lvl) = level.lock() {
                    self.sink.emit(UiEvent::AudioLevel(*lvl));
                }
            }
            let mut samples = match buffer.lock() {
                Ok(mut buf) => std::mem::take(&mut *buf),
                Err(_) => return,
            };
            self.feed(&mut samples, &mut recognize);
        }
    }
}

fn seconds(secs: f32) -> usize {
    (secs.max(0.0) * TARGET_SAMPLE_RATE as f32) as usize
}

/// The quietest spot (in samples) within 0.3 s of `secs`, so that a cut in the
/// middle of speech falls between two words rather than inside one.
fn quietest_near(audio: &[f32], secs: f32) -> usize {
    let frame = seconds(0.04);
    let from = seconds(secs - 0.3);
    let to = seconds(secs + 0.3).min(audio.len());
    (from..to.saturating_sub(frame))
        .step_by(frame / 2)
        .min_by(|a, b| {
            let loudness = |at: usize| audio::rms(&audio[at..at + frame]);
            loudness(*a).total_cmp(&loudness(*b))
        })
        .map_or(seconds(secs).min(audio.len()), |at| at + frame / 2)
}

/// Splits plain text into words. Their times are unknown (all zero), which makes
/// [`StreamState`] spread them over the audio.
fn untimed_words(text: &str) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for part in text.split_whitespace() {
        let mut previous: Option<char> = None;
        for c in part.chars() {
            // CJK characters are words of their own; punctuation never is.
            let continues = previous
                .is_some_and(|p| !c.is_alphanumeric() || !(stream::is_cjk(c) || stream::is_cjk(p)));
            match words.last_mut() {
                Some(word) if continues => word.text.push(c),
                _ => words.push(Word::new(&c.to_string(), 0.0, 0.0)),
            }
            previous = Some(c);
        }
    }
    words
}

pub(crate) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod latency_profile {
    use super::*;
    use std::time::Instant;

    fn read_wav_16k(path: &str) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let (mut pos, mut rate, mut ch) = (12usize, 0u32, 1u16);
        let mut data: &[u8] = &[];
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let body = &bytes[pos + 8..(pos + 8 + size).min(bytes.len())];
            if id == b"fmt " {
                ch = u16::from_le_bytes(body[2..4].try_into().unwrap());
                rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            } else if id == b"data" {
                data = body;
            }
            pos += 8 + size + (size & 1);
        }
        #[allow(clippy::chunks_exact_to_as_chunks)]
        let il: Vec<f32> = data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        audio::resample_linear(&audio::downmix(&il, ch as usize), rate, 16_000)
    }

    /// Prints per-call inference time for different window sizes and models.
    /// `UNICAPTIONS_TEST_WAV=... UNICAPTIONS_TEST_MODELS=tiny=<path>,base=<path> cargo test --release -p unicaptions-core latency_profile -- --ignored --nocapture`
    #[test]
    #[ignore = "profiling aid; needs models and a wav"]
    fn inference_time_per_window() {
        let samples = read_wav_16k(&std::env::var("UNICAPTIONS_TEST_WAV").unwrap());
        for spec in std::env::var("UNICAPTIONS_TEST_MODELS").unwrap().split(',') {
            let (name, path) = spec.split_once('=').unwrap();
            let t = Instant::now();
            let ctx =
                WhisperContext::new_with_params(path, WhisperContextParameters::default()).unwrap();
            let mut state = ctx.create_state().unwrap();
            println!("[{name}] model load + state: {:?}", t.elapsed());
            for secs in [3.0f32, 3.0, 3.0, 1.5, 1.0, 3.0] {
                let n = (secs * 16_000.0) as usize;
                let chunk = &samples[16_000..(16_000 + n).min(samples.len())];
                let t = Instant::now();
                let text = transcribe_local(&mut state, chunk, "en").unwrap();
                println!("[{name}] {secs}s window -> {:?}  {text:?}", t.elapsed());
            }
        }
    }
}

#[cfg(test)]
mod captioner_tests {
    use super::*;
    use crate::events::FnSink;

    #[test]
    fn local_cadence_shows_a_caption_after_about_a_second() {
        let c = LOCAL_CADENCE;
        assert!(!c.ready(8_000, 8_000, true), "0.5 s is too little audio");
        assert!(c.ready(16_000, 16_000, true));
        assert!(
            !c.ready(40_000, 3_000, true),
            "wait for ~0.4 s of new audio"
        );
        assert!(c.ready(40_000, 6_400, true));
        assert!(c.ready(13_000, 6_400, false));
    }

    #[test]
    fn a_short_word_in_a_long_silence_counts_as_speech() {
        let mut audio = vec![0.0f32; 48_000];
        assert!(!has_speech(&audio, SILENCE_RMS_THRESHOLD));
        assert!(!has_speech(&[], SILENCE_RMS_THRESHOLD));
        audio[40_000..43_200].fill(0.15);
        assert!(has_speech(&audio, SILENCE_RMS_THRESHOLD));
    }

    #[test]
    fn cuts_fall_into_the_gap_between_words() {
        let mut audio = vec![0.2f32; 32_000];
        audio[17_000..19_000].fill(0.0);
        let cut = quietest_near(&audio, 1.0);
        assert!((17_000..19_000).contains(&cut), "{cut}");
        assert!(quietest_near(&audio, 9.0) <= audio.len());
        assert_eq!(quietest_near(&[], 1.0), 0);
    }

    #[test]
    fn plain_text_is_split_into_words() {
        let text =
            |t: &str| -> Vec<String> { untimed_words(t).into_iter().map(|w| w.text).collect() };
        assert_eq!(text(" Dzień dobry, panie."), ["Dzień", "dobry,", "panie."]);
        assert_eq!(text("你好。AI 世"), ["你", "好。", "AI", "世"]);
    }

    /// Speech, then silence: words are only appended, and the caption is cleared
    /// once, with a session that makes late words recognisable.
    #[test]
    fn captions_are_appended_and_cleared_after_a_long_silence() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let sink: SharedSink = Arc::new(FnSink(move |e| log.lock().unwrap().push(e)));
        let mut captioner = Captioner::new(sink, None, "en", LOCAL_CADENCE);
        let spoken = ["one", "two", "three", "four"];
        for tick in 0..80 {
            // 0.1 s per tick: 2 s of speech (two words a second), then silence
            let level = if tick < 20 { 0.2 } else { 0.0 };
            captioner.feed(&mut vec![level; 1_600], |audio, lang| {
                assert_eq!(lang, "en");
                let secs = audio.len() as f32 / 16_000.0;
                let words = spoken
                    .iter()
                    .enumerate()
                    .map(|(i, w)| Word::new(w, i as f32 * 0.5, i as f32 * 0.5 + 0.4))
                    .filter(|w| w.t1 <= secs)
                    .collect();
                Ok(Transcription {
                    words,
                    detected_lang: None,
                })
            });
        }
        let events = events.lock().unwrap();
        let mut text = String::new();
        let mut cleared = Vec::new();
        let mut started = 0;
        for event in events.iter() {
            match event {
                UiEvent::Caption(CaptionEvent::Append { session, words, .. }) => {
                    assert!(cleared.is_empty(), "nothing is said after the pause");
                    started = *session;
                    words.iter().for_each(|w| w.append_to(&mut text));
                }
                UiEvent::Caption(CaptionEvent::Clear { at }) => cleared.push(*at),
                _ => {}
            }
        }
        assert_eq!(text, "one two three four");
        assert_eq!(cleared.len(), 1);
        assert!(cleared[0] >= started);
    }
}

#[cfg(test)]
mod word_tests {
    use super::*;

    fn tok(t: &str, a: f32, b: f32) -> (String, f32, f32) {
        (t.to_string(), a, b)
    }

    #[test]
    fn tokens_group_into_words_with_spans() {
        let words = group_tokens(&[
            tok(" Hel", 0.0, 0.2),
            tok("lo", 0.2, 0.4),
            tok(",", 0.4, 0.45),
            tok(" world", 0.5, 0.9),
        ]);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Hello,");
        assert_eq!((words[0].t0, words[0].t1), (0.0, 0.45));
        assert_eq!(words[1].text, "world");
    }

    #[test]
    fn cjk_tokens_are_separate_units() {
        let words = group_tokens(&[tok("字", 0.0, 0.2), tok("幕", 0.2, 0.4)]);
        assert_eq!(words.len(), 2);
    }

    #[test]
    fn annotations_and_special_tokens_are_recognised() {
        assert!(is_special_token("[_BEG_]"));
        assert!(is_special_token("<|endoftext|>"));
        assert!(!is_special_token(" hello"));
        assert!(is_annotation("[MUSIC]"));
        assert!(is_annotation(" (applause) "));
        assert!(!is_annotation("[not closed"));
        assert!(!is_annotation("real words"));
    }

    #[test]
    fn language_lock_needs_two_agreeing_detections() {
        let mut l = LanguageLock::new("auto");
        assert_eq!(l.current(), "auto");
        l.observe(Some("pl".into()), true);
        assert_eq!(l.current(), "auto");
        l.observe(Some("ru".into()), true); // flipped: not yet trusted
        assert_eq!(l.current(), "auto");
        // alternating detections never lock
        l.observe(Some("pl".into()), true);
        assert_eq!(l.current(), "auto");
        // two in a row lock it
        let mut l = LanguageLock::new("auto");
        l.observe(Some("pl".into()), true);
        l.observe(Some("pl".into()), true);
        assert_eq!(l.current(), "pl");
        // later detections do not unlock it mid-utterance
        l.observe(Some("en".into()), true);
        assert_eq!(l.current(), "pl");
        l.reset_utterance();
        assert_eq!(l.current(), "auto");
    }

    #[test]
    fn effective_language_is_the_setting_or_the_lock() {
        let mut l = LanguageLock::new("auto");
        assert_eq!(l.effective(), None);
        l.observe(Some("pl".into()), true);
        assert_eq!(l.effective(), None, "one detection is not trusted yet");
        l.observe(Some("pl".into()), true);
        assert_eq!(l.effective().as_deref(), Some("pl"));
        l.reset_utterance();
        assert_eq!(l.effective(), None);
        assert_eq!(LanguageLock::new("de").effective().as_deref(), Some("de"));
    }

    #[test]
    fn language_lock_ignores_empty_results_and_fixed_languages() {
        let mut l = LanguageLock::new("auto");
        l.observe(Some("pl".into()), false);
        l.observe(Some("pl".into()), false);
        assert_eq!(l.current(), "auto");
        let mut fixed = LanguageLock::new("pl");
        fixed.observe(Some("en".into()), true);
        fixed.observe(Some("en".into()), true);
        assert_eq!(fixed.current(), "pl");
    }
}

/// Feeds a WAV into the real local pipeline and prints how the captions evolve.
/// Ignored: needs a model and a recording. With `UNICAPTIONS_TEST_TARGET` it also
/// translates (in real time, like the app), which needs `UNICAPTIONS_TEST_HOME`
/// with the model downloaded.
///
/// `UNICAPTIONS_TEST_WAV=... UNICAPTIONS_TEST_MODEL=<ggml.bin> UNICAPTIONS_TEST_LANG=pl|auto|en \
///   cargo test --release -p unicaptions-core --lib streaming_timeline -- --ignored --nocapture`
#[cfg(test)]
mod streaming_profile {
    use super::*;
    use crate::events::FnSink;
    use crate::translate::Router;
    use std::time::Instant;

    fn read_wav_16k(path: &str) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let (mut pos, mut rate, mut ch) = (12usize, 0u32, 1u16);
        let mut data: &[u8] = &[];
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let body = &bytes[pos + 8..(pos + 8 + size).min(bytes.len())];
            if id == b"fmt " {
                ch = u16::from_le_bytes(body[2..4].try_into().unwrap());
                rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            } else if id == b"data" {
                data = body;
            }
            pos += 8 + size + (size & 1);
        }
        #[allow(clippy::chunks_exact_to_as_chunks)]
        let il: Vec<f32> = data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        audio::resample_linear(&audio::downmix(&il, ch as usize), rate, 16_000)
    }

    #[test]
    #[ignore = "profiling aid; needs a model and a wav"]
    fn streaming_timeline() {
        let mut samples = read_wav_16k(&std::env::var("UNICAPTIONS_TEST_WAV").unwrap());
        samples.extend(vec![0.0f32; 16_000 * 6]);
        let model = std::env::var("UNICAPTIONS_TEST_MODEL").unwrap();
        let lang = std::env::var("UNICAPTIONS_TEST_LANG").unwrap_or_else(|_| "auto".into());
        let target = std::env::var("UNICAPTIONS_TEST_TARGET").ok();

        let ctx =
            WhisperContext::new_with_params(&model, WhisperContextParameters::default()).unwrap();
        let mut state = ctx.create_state().unwrap();
        transcribe_local(&mut state, &[0.0; 16_000], &lang).unwrap();

        // Milliseconds of audio played so far.
        let clock = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (now, texts) = (clock.clone(), Mutex::new([String::new(), String::new()]));
        let sink: SharedSink = Arc::new(FnSink(move |e| {
            let at = now.load(Ordering::SeqCst) as f32 / 1000.0;
            let mut texts = texts.lock().unwrap();
            match e {
                UiEvent::Caption(CaptionEvent::Append { track, words, .. }) => {
                    let i = usize::from(track == Track::Translation);
                    let before = texts[i].len();
                    words.iter().for_each(|w| w.append_to(&mut texts[i]));
                    println!("  +{at:5.2}s  {track:?} += {:?}", &texts[i][before..]);
                }
                UiEvent::Caption(CaptionEvent::Clear { .. }) => {
                    println!("  +{at:5.2}s  clear");
                    for text in texts.iter_mut().map(std::mem::take) {
                        println!("FINAL {}", text.replace('\n', " / "));
                    }
                }
                _ => {}
            }
        }));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (queue, worker) = target
            .as_ref()
            .and_then(|target| {
                let home = std::env::var("UNICAPTIONS_TEST_HOME").unwrap();
                let router = Router::new(
                    crate::paths::Paths::in_dir(std::path::Path::new(&home)),
                    sink.clone(),
                    rt.handle().clone(),
                    Arc::new(tokio::sync::Mutex::new(())),
                    &lang,
                    target,
                );
                let backend = live::Backend::Local(Box::new(router));
                live::spawn(sink.clone(), rt.handle().clone(), stop.clone(), backend)
            })
            .unzip();

        let mut captioner = Captioner::new(sink, queue, &lang, LOCAL_CADENCE);
        let (mut passes, mut busy) = (0, Duration::ZERO);
        let started = Instant::now();
        let (mut fed, mut played) = (0, 0);
        while played < samples.len() {
            let tick = if target.is_some() {
                thread::sleep(POLL_INTERVAL);
                (seconds(started.elapsed().as_secs_f32()) - fed).min(samples.len() - played)
            } else {
                400
            };
            fed += tick;
            let end = (played + tick).min(samples.len());
            clock.store(end / 16, Ordering::SeqCst);
            captioner.feed(&mut samples[played..end].to_vec(), |audio, language| {
                let t = Instant::now();
                let result = transcribe_words(&mut state, audio, language);
                passes += 1;
                busy += t.elapsed();
                result
            });
            played = end;
        }
        stop.store(true, Ordering::SeqCst);
        if let Some(worker) = worker {
            worker.join().unwrap();
        }
        println!("{passes} passes, {:?} on average", busy / passes.max(1));
    }
}

#[cfg(test)]
mod silence_tests {
    use super::*;

    /// 16 kHz test signal: `(seconds, loud)` segments.
    fn signal(segments: &[(f32, bool)]) -> Vec<f32> {
        let mut out = Vec::new();
        for (secs, loud) in segments {
            let n = (secs * 16_000.0) as usize;
            out.extend((0..n).map(|i| {
                if *loud {
                    0.2 * ((i as f32) * 0.3).sin()
                } else {
                    0.0
                }
            }));
        }
        out
    }

    #[test]
    fn a_pause_at_the_end_is_found_with_its_start_time() {
        // speech 0-1.5 s, then 1 s of silence
        let a = signal(&[(1.5, true), (1.0, false)]);
        let start = trailing_silence_start(&a, 0.6).expect("pause");
        assert!((1.4..=1.6).contains(&start), "start = {start}");
    }

    #[test]
    fn no_pause_while_speech_continues_to_the_end() {
        let a = signal(&[(0.5, false), (2.0, true)]);
        assert_eq!(trailing_silence_start(&a, 0.6), None);
    }

    #[test]
    fn a_too_short_pause_is_not_a_pause() {
        let a = signal(&[(1.5, true), (0.3, false)]);
        assert_eq!(trailing_silence_start(&a, 0.6), None);
        assert_eq!(trailing_silence_start(&[], 0.6), None);
    }

    #[test]
    fn a_silence_in_the_middle_is_ignored() {
        let a = signal(&[(1.0, true), (1.0, false), (1.0, true)]);
        assert_eq!(trailing_silence_start(&a, 0.6), None);
    }

    #[test]
    fn all_silent_audio_reports_a_pause_from_the_start() {
        let a = signal(&[(1.5, false)]);
        let start = trailing_silence_start(&a, 0.6).expect("pause");
        assert!(start < 0.05, "start = {start}");
    }

    #[test]
    fn silence_is_tracked_across_pushes_and_reset_by_speech() {
        let mut t = SilenceTracker::default();
        let quiet = vec![0.0f32; 400];
        let loud = vec![0.2f32; 400];
        for _ in 0..10 {
            t.push(&quiet, 0.004);
        }
        assert!(t.silent_for(4_000));
        assert!(!t.silent_for(4_001));
        t.push(&loud, 0.004);
        assert!(!t.silent_for(1));
        t.push(&[], 0.004);
        assert!(!t.silent_for(1));
    }
}
