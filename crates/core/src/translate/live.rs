//! Live translation that only ever adds words.
//!
//! The source text arrives word by word. Translating "the last N words" again on
//! every update rewrites the whole line each time, so instead:
//!
//! * The source is split into **segments** (a sentence, or a long clause). A
//!   finished segment is translated once more in full and then never again.
//! * While a segment is still being spoken it is re-translated as it grows, but
//!   the decoder is *forced* to start with the words already shown, so it can only
//!   continue them. New words are shown once two translations in a row agree on
//!   them, except for the last few, which depend on what is said next
//!   (Arivazhagan et al. 2020: prefix-constrained re-translation with mask-k).
//!
//! DeepL cannot be forced to continue a given text (and bills every character), so
//! it only gets finished segments, which are kept shorter.

use super::Router;
use crate::asr::stream::{is_cjk, is_sentence_break};
use crate::events::{CaptionEvent, CaptionWord, SharedSink, Track, UiEvent};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;
use tokio::runtime::Handle;

/// Words withheld from the end of an unfinished segment's translation.
const MASK_WORDS: usize = 2;

pub enum Backend {
    Local(Box<Router>),
    Cloud {
        api_key: String,
        target_lang: String,
    },
}

/// When a segment ends even though the sentence does not (in words).
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// At a comma or similar, once it is this long.
    clause: usize,
    /// Anywhere, once it is this long.
    max: usize,
}

const LOCAL_LIMITS: Limits = Limits {
    clause: 14,
    max: 28,
};
const CLOUD_LIMITS: Limits = Limits { clause: 5, max: 12 };

/// A piece of source text that is translated as a unit.
#[derive(Debug, Clone, PartialEq)]
struct Segment {
    id: u64,
    session: u128,
    text: String,
    /// Spoken language, when known.
    source: Option<String>,
    /// Nothing will be added to it.
    closed: bool,
    /// It follows a finished sentence, so its translation starts a new line.
    new_line: bool,
}

impl Segment {
    /// Length in words; CJK text has no spaces, so count ~2 characters as one.
    fn len(&self) -> usize {
        let cjk = self.text.chars().filter(|c| is_cjk(*c)).count();
        self.text.split_whitespace().count() + cjk / 2
    }
}

/// Splits the source words into segments and queues them for translation.
struct Segmenter {
    queue: VecDeque<Segment>,
    limits: Limits,
    next_id: u64,
    after_sentence: bool,
}

impl Segmenter {
    fn new(limits: Limits) -> Self {
        Self {
            queue: VecDeque::new(),
            limits,
            next_id: 0,
            after_sentence: false,
        }
    }

    fn open(&mut self) -> Option<&mut Segment> {
        self.queue.back_mut().filter(|s| !s.closed)
    }

    fn close(&mut self) {
        let Some(open) = self.open() else { return };
        open.closed = true;
        let ended = open
            .text
            .split_whitespace()
            .last()
            .is_some_and(is_sentence_break);
        self.after_sentence = ended;
    }

    fn push(&mut self, words: &[CaptionWord], session: u128, source: Option<&str>) {
        for word in words {
            if word.new_line {
                self.close();
            }
            // A comma or a long run ends the segment, but only now that another
            // word follows: the punctuation may arrive after its word.
            let Limits { clause, max } = self.limits;
            if !word.glued || word.text.chars().any(is_cjk) {
                let full = self.open().is_some_and(|s| {
                    let n = s.len();
                    let at_comma = s.text.ends_with([',', ';', ':', '\u{3001}', '\u{FF0C}']);
                    n >= max || (n >= clause && at_comma)
                });
                if full {
                    self.close();
                }
            }
            if self.open().is_none() {
                if word.text.chars().all(|c| !c.is_alphanumeric()) {
                    continue; // punctuation of a segment that is already done
                }
                self.next_id += 1;
                self.queue.push_back(Segment {
                    id: self.next_id,
                    session,
                    text: String::new(),
                    source: None,
                    closed: false,
                    new_line: self.after_sentence,
                });
                self.after_sentence = false;
            }
            if let Some(open) = self.open() {
                word.append_to(&mut open.text);
            }
        }
        for segment in &mut self.queue {
            if segment.source.is_none() {
                segment.source = source.map(str::to_string);
            }
        }
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.after_sentence = false;
    }
}

/// The recogniser's side of the translation worker.
pub struct TranslateQueue {
    segments: Mutex<Segmenter>,
    wake: Condvar,
}

impl TranslateQueue {
    /// More words were spoken.
    pub fn push(&self, words: &[CaptionWord], session: u128, source: Option<&str>) {
        if let Ok(mut s) = self.segments.lock() {
            s.push(words, session, source);
            self.wake.notify_one();
        }
    }

    /// The speaker stopped: finish the translation of what was said. `guess` is
    /// the best guess of the spoken language, in case it was never certain.
    pub fn finish(&self, guess: Option<&str>) {
        if let Ok(mut s) = self.segments.lock() {
            s.close();
            s.push(&[], 0, guess);
            self.wake.notify_one();
        }
    }

    /// The captions were cleared; what is still queued would come too late.
    pub fn clear(&self) {
        if let Ok(mut s) = self.segments.lock() {
            s.clear();
        }
    }
}

/// How many tokens of `current` can be shown, given that `shown` are on screen
/// already and the previous translation (of a shorter source) was `previous`.
/// `starts_word(i)`: does token `i` of `current` start a new word?
fn stable_tokens(
    shown: usize,
    previous: &[u32],
    current: &[u32],
    starts_word: impl Fn(usize) -> bool,
) -> usize {
    let agreed = previous
        .iter()
        .zip(current)
        .take_while(|(a, b)| a == b)
        .count();
    // Where words end: before every token that starts one (and at the very end).
    let mut ends: Vec<usize> = (1..current.len()).filter(|i| starts_word(*i)).collect();
    ends.push(current.len());
    let allowed = ends.len().saturating_sub(MASK_WORDS);
    ends[..allowed]
        .iter()
        .rev()
        .copied()
        .find(|end| *end <= agreed)
        .unwrap_or(0)
        .max(shown)
}

/// Splits newly added translated text into caption words. `fresh`: it is the
/// beginning of a segment, so it is separated from what came before.
fn to_words(added: &str, fresh: bool, new_line: bool) -> Vec<CaptionWord> {
    let mut words: Vec<CaptionWord> = Vec::new();
    let mut spaced = fresh;
    let mut previous_cjk = false;
    for c in added.chars() {
        if c.is_whitespace() {
            spaced = true;
            continue;
        }
        let cjk = is_cjk(c);
        let first = words.is_empty();
        match words.last_mut() {
            Some(word) if !spaced && !cjk && !previous_cjk => word.text.push(c),
            _ => words.push(CaptionWord {
                text: c.to_string(),
                glued: !spaced || (cjk && first),
                new_line: false,
            }),
        }
        spaced = false;
        previous_cjk = cjk;
    }
    if let Some(first) = words.first_mut().filter(|_| fresh) {
        first.new_line = new_line;
    }
    words
}

/// Progress on the segment being translated.
#[derive(Default)]
struct Progress {
    id: u64,
    /// Source text of the last translation.
    source: String,
    /// The last translation, as tokens.
    tokens: Vec<u32>,
    /// How many of them are on screen.
    shown: usize,
    shown_text: String,
}

fn translate_local(
    router: &mut Router,
    segment: &Segment,
    progress: &mut Progress,
) -> Vec<CaptionWord> {
    let forced = progress.tokens[..progress.shown].to_vec();
    let Some(result) = router.translate_onwards(&segment.text, segment.source.as_deref(), &forced)
    else {
        return Vec::new();
    };
    let shown = if segment.closed {
        result.tokens.len()
    } else {
        stable_tokens(progress.shown, &progress.tokens, &result.tokens, |i| {
            result.starts_word[i]
        })
    };
    let text = router.decode(&result.tokens[..shown]);
    let words = match text.strip_prefix(progress.shown_text.as_str()) {
        Some(added) => to_words(added, progress.shown_text.is_empty(), segment.new_line),
        None => Vec::new(),
    };
    progress.tokens = result.tokens;
    progress.shown = shown;
    progress.shown_text = text;
    words
}

/// Spawns the thread that translates off the recogniser's hot path, so a slow
/// translation never delays the captions themselves.
pub fn spawn(
    sink: SharedSink,
    rt: Handle,
    stop_flag: Arc<AtomicBool>,
    mut backend: Backend,
) -> Option<(Arc<TranslateQueue>, thread::JoinHandle<()>)> {
    let limits = match &backend {
        Backend::Local(_) => LOCAL_LIMITS,
        Backend::Cloud { .. } => CLOUD_LIMITS,
    };
    let queue = Arc::new(TranslateQueue {
        segments: Mutex::new(Segmenter::new(limits)),
        wake: Condvar::new(),
    });
    let worker_queue = queue.clone();
    let worker = move || {
        let mut progress = Progress::default();
        // The previous source segment, which DeepL uses as context.
        let mut context = String::new();
        while let Some(segment) = next_job(&worker_queue, &stop_flag, &progress, &backend) {
            if progress.id != segment.id {
                progress = Progress {
                    id: segment.id,
                    ..Progress::default()
                };
            }
            let words = match &mut backend {
                Backend::Local(router) => translate_local(router, &segment, &mut progress),
                Backend::Cloud {
                    target_lang: target,
                    ..
                } if segment.source.as_ref() == Some(target) => Vec::new(),
                Backend::Cloud {
                    api_key,
                    target_lang,
                } => {
                    let request =
                        super::cloud::translate(api_key, &segment.text, target_lang, &context);
                    let result = rt.block_on(request);
                    context.clone_from(&segment.text);
                    match result {
                        Ok(text) => to_words(&text, true, segment.new_line),
                        Err(e) => {
                            eprintln!("cloud translation error: {e}");
                            Vec::new()
                        }
                    }
                }
            };
            progress.source = segment.text;
            if !words.is_empty() {
                sink.emit(UiEvent::Caption(CaptionEvent::Append {
                    track: Track::Translation,
                    session: segment.session,
                    words,
                }));
            }
        }
    };
    let handle = thread::Builder::new()
        .name("unicaptions-translate".into())
        .spawn(worker)
        .ok()?;
    Some((queue, handle))
}

/// Waits for something to translate: the oldest segment, if it is finished or has
/// grown since its last translation. `None` means captioning stopped.
fn next_job(
    queue: &TranslateQueue,
    stop_flag: &AtomicBool,
    progress: &Progress,
    backend: &Backend,
) -> Option<Segment> {
    let mut segments = queue.segments.lock().ok()?;
    loop {
        if stop_flag.load(Ordering::SeqCst) {
            return None;
        }
        if let Some(front) = segments.queue.front() {
            // The local models need to know the source language; it may still be
            // being detected. DeepL works it out by itself.
            let local = matches!(backend, Backend::Local(_));
            let known = front.source.is_some() || !local;
            if front.closed && known {
                return segments.queue.pop_front();
            }
            let grown = front.id != progress.id || front.text != progress.source;
            if local && known && !front.closed && grown {
                return Some(front.clone());
            }
        }
        segments = queue
            .wake
            .wait_timeout(segments, Duration::from_millis(200))
            .ok()?
            .0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(s: &mut Segmenter, text: &str) {
        for (n, line) in text.split('\n').enumerate() {
            for (i, w) in line.split(' ').filter(|w| !w.is_empty()).enumerate() {
                let word = CaptionWord {
                    text: w.into(),
                    glued: false,
                    new_line: n > 0 && i == 0,
                };
                s.push(&[word], 1, Some("pl"));
            }
        }
    }

    fn texts(s: &Segmenter) -> Vec<(&str, bool)> {
        s.queue
            .iter()
            .map(|q| (q.text.as_str(), q.closed))
            .collect()
    }

    #[test]
    fn every_sentence_is_its_own_segment() {
        let mut s = Segmenter::new(LOCAL_LIMITS);
        say(&mut s, "Dzień dobry wszystkim.\nDzisiaj jest");
        assert_eq!(
            texts(&s),
            [("Dzień dobry wszystkim.", true), ("Dzisiaj jest", false)]
        );
        assert!(!s.queue[0].new_line);
        assert!(s.queue[1].new_line, "a new sentence starts a new line");
        s.close();
        assert!(s.queue[1].closed);
        say(&mut s, "ładnie");
        assert!(!s.queue[2].new_line, "the sentence goes on after a pause");
    }

    #[test]
    fn long_sentences_are_split_at_a_comma_or_when_far_too_long() {
        let mut s = Segmenter::new(Limits { clause: 3, max: 5 });
        say(&mut s, "a, b c, d e f g h i j");
        let got: Vec<&str> = texts(&s).iter().map(|t| t.0).collect();
        assert_eq!(got, ["a, b c,", "d e f g h", "i j"]);
    }

    #[test]
    fn late_punctuation_joins_its_word_and_never_opens_a_segment() {
        let mut s = Segmenter::new(LOCAL_LIMITS);
        let stop = CaptionWord {
            text: ".".into(),
            glued: true,
            new_line: false,
        };
        say(&mut s, "koniec zdania");
        s.push(std::slice::from_ref(&stop), 1, None);
        assert_eq!(texts(&s), [("koniec zdania.", false)]);
        s.close();
        s.push(&[stop], 1, None);
        assert_eq!(s.queue.len(), 1);
    }

    #[test]
    fn a_segment_waiting_for_the_language_gets_it_later() {
        let mut s = Segmenter::new(LOCAL_LIMITS);
        let word = CaptionWord {
            text: "Hola".into(),
            ..CaptionWord::default()
        };
        s.push(&[word], 1, None);
        assert_eq!(s.queue[0].source, None);
        s.push(&[], 1, Some("es"));
        s.push(&[], 1, Some("pt"));
        assert_eq!(s.queue[0].source.as_deref(), Some("es"));
    }

    #[test]
    fn unfinished_translations_show_agreed_words_but_not_the_last_ones() {
        // two tokens per word
        let word = |i: usize| i.is_multiple_of(2);
        // first translation: nothing to agree with yet
        assert_eq!(stable_tokens(0, &[], &[1, 2, 3, 4, 5, 6, 7, 8], word), 0);
        // all agree: the last two words are withheld
        let t = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(stable_tokens(0, &t, &t, word), 4);
        // they differ in the middle of the second word: only the first is shown
        assert_eq!(stable_tokens(0, &[1, 2, 3, 9], &t, word), 2);
        // what is on screen stays
        assert_eq!(stable_tokens(6, &[1, 9], &t, word), 6);
        assert_eq!(stable_tokens(0, &[], &[], word), 0);
    }

    fn text_of(words: &[CaptionWord]) -> String {
        let mut text = String::from("X");
        words.iter().for_each(|w| w.append_to(&mut text));
        text
    }

    #[test]
    fn added_text_becomes_caption_words() {
        assert_eq!(
            text_of(&to_words("Good morning", true, false)),
            "X Good morning"
        );
        assert_eq!(
            text_of(&to_words("Good morning", true, true)),
            "X\nGood morning"
        );
        // continuing a segment
        assert_eq!(
            text_of(&to_words(" my friends.", false, true)),
            "X my friends."
        );
        assert_eq!(text_of(&to_words(", my", false, true)), "X, my");
        // Chinese: one unit per character, no spaces
        let zh = to_words("你好，AI 世界", true, false);
        assert_eq!(text_of(&zh), "X你好，AI 世界");
        assert!(zh.len() >= 5);
        assert!(to_words("", true, true).is_empty());
    }
}
