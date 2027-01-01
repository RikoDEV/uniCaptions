//! Events flowing from the engine's worker threads to the UI.
//!
//! Core code only knows about the [`EventSink`] trait; the GUI crate implements
//! it with a channel plus a repaint request.

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelKind {
    Whisper,
    Translate,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelKind::Whisper => "whisper",
            ModelKind::Translate => "translate",
        }
    }
}

/// One word of a caption. Words are only ever added, never changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptionWord {
    pub text: String,
    /// No space before it: CJK text, or punctuation belonging to the last word.
    pub glued: bool,
    /// It starts a new sentence, which goes on a new line.
    pub new_line: bool,
}

impl CaptionWord {
    /// Adds the word to running text.
    pub fn append_to(&self, text: &mut String) {
        if self.new_line && !text.is_empty() {
            text.push('\n');
        } else if !self.glued && !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&self.text);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    Original,
    Translation,
}

/// One caption update. Captions are append-only: what is on screen stays as it
/// is until the whole caption is cleared.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptionEvent {
    /// Add words to the end of a track. `session` is when (ms) the utterance
    /// started; words of a session older than the last clear arrive too late and
    /// must be dropped.
    Append {
        track: Track,
        session: u128,
        words: Vec<CaptionWord>,
    },
    /// The utterance is over: empty both tracks. Sessions before `at` are over.
    Clear { at: u128 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// RMS input level in [0, ~1].
    AudioLevel(f32),
    Caption(CaptionEvent),
    /// Download progress in [0, 1]. `id` is the whisper size or translate language.
    ModelProgress {
        kind: ModelKind,
        id: String,
        progress: f64,
    },
    /// A download finished (successfully or not).
    ModelDownloadFinished {
        kind: ModelKind,
        id: String,
        result: Result<(), String>,
    },
    CaptioningStarted,
    CaptioningFailed(String),
    CaptioningStopped,
    /// Local translation cannot do this language combination.
    TranslationUnavailable {
        source: String,
        target: String,
    },
    /// Translation failed (model could not be loaded, ...). Captioning goes on.
    TranslationFailed(String),
}

pub trait EventSink: Send + Sync {
    fn emit(&self, event: UiEvent);
}

pub type SharedSink = Arc<dyn EventSink>;

/// Sink that drops every event. Handy for tests and headless use.
pub struct NullSink;

impl EventSink for NullSink {
    fn emit(&self, _event: UiEvent) {}
}

/// Sink that forwards events to a closure.
pub struct FnSink<F: Fn(UiEvent) + Send + Sync>(pub F);

impl<F: Fn(UiEvent) + Send + Sync> EventSink for FnSink<F> {
    fn emit(&self, event: UiEvent) {
        (self.0)(event)
    }
}
