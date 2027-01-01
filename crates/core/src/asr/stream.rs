//! Turns a stream of repeated whole-window hypotheses into captions that only
//! ever **grow** (YouTube style).
//!
//! The recogniser transcribes the same audio again and again as it gets longer,
//! and every pass may word it a little differently. The rule here is simple:
//!
//! * A word is shown once two consecutive passes agree on it ("LocalAgreement-2",
//!   Macháček et al. 2023) and it is not at the very edge of the audio.
//! * A word that has been shown is final. It is never changed, moved or removed,
//!   so [`StreamState::update`] returns just the *new* words.
//! * To find out which words of a pass are new, the pass is aligned with the words
//!   already shown by their **text**; Whisper's word timestamps are too inaccurate
//!   for that and only break ties.
//!
//! Audio is cut (so it is not transcribed again) during a pause, or, if the
//! speaker never pauses, well inside the words already shown: the overlap that is
//! left lets the next pass be aligned.
//!
//! Pure logic, no Whisper dependency, so it is unit-testable.

use crate::events::CaptionWord;

/// One recognised word with its time span inside the current audio window.
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub text: String,
    /// Seconds from the start of the current audio window.
    pub t0: f32,
    pub t1: f32,
}

impl Word {
    pub fn new(text: &str, t0: f32, t1: f32) -> Self {
        Self {
            text: text.to_string(),
            t0,
            t1,
        }
    }
}

/// A word two passes agree on must also end this long (seconds) before the end of
/// the audio: a word that is still being spoken is often misheard twice in a row.
const AGREE_MIN_AGE: f32 = 0.3;
/// Words older than this are shown even if the passes keep disagreeing.
const GIVE_UP_AGE: f32 = 3.0;
/// A pause at the end of the audio must last this long before every word is
/// taken as final and the audio is cut.
pub const PAUSE_SECS: f32 = 0.6;
/// If speech never pauses, the audio is cut anyway once it gets long, keeping about
/// this much (seconds) of words that are already shown.
const OVERLAP_SECS: f32 = 3.0;
/// Most shown words that a pass is aligned with.
const MAX_SHOWN: usize = 60;
/// Shown words remembered across a pause, to recognise an echo of them.
const ECHO_WORDS: usize = 6;

/// CJK scripts have no spaces between words.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2FDF | 0x3000..=0x303F | 0x3040..=0x30FF | 0x3100..=0x312F
        | 0x31F0..=0x31FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x2FA1F)
}

/// Comparison key: letters/digits only, lower-cased, so "Hello," == "hello".
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn common_prefix_len(a: &[Word], b: &[Word]) -> usize {
    a.iter()
        .zip(b)
        .take_while(|(x, y)| norm(&x.text) == norm(&y.text))
        .count()
}

/// How different two words are: 0 = the same, 1 = nothing in common.
fn word_distance(a: &str, b: &str) -> f32 {
    let (a, b): (Vec<char>, Vec<char>) = (norm(a).chars().collect(), norm(b).chars().collect());
    if a == b {
        return 0.0;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut diagonal = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let substituted = diagonal + usize::from(a[i - 1] != b[j - 1]);
            diagonal = row[j];
            row[j] = substituted.min(row[j] + 1).min(row[j - 1] + 1);
        }
    }
    row[b.len()] as f32 / a.len().max(b.len()).max(1) as f32
}

/// How many words at the start of `hyp` are the words in `shown`, as heard by
/// this pass: the prefix of `hyp` with the smallest edit distance to `shown`.
/// Among similar candidates the one ending where `shown` ended wins. The
/// audio of the first shown words may be gone: they have negative times, give or
/// take Whisper's inaccuracy.
fn already_shown(shown: &[Word], hyp: &[Word]) -> usize {
    /// Cost of ending one second away from where the shown words ended.
    const PER_SECOND: f32 = 0.4;
    let Some(last) = shown.last() else {
        return 0;
    };
    let clipped = shown[0].t0 < 0.0;
    // Cost of this pass not hearing a shown word at the start of the window.
    let unheard = |word: &Word| match word.t1 {
        t if t < 0.0 => 0.1,
        t if clipped && t < 1.5 => 0.4,
        _ => 1.0,
    };
    let mut row: Vec<f32> = (0..=hyp.len()).map(|j| j as f32).collect();
    for word in shown {
        let mut diagonal = row[0];
        row[0] += unheard(word);
        for j in 1..=hyp.len() {
            let substituted = diagonal + 0.8 * word_distance(&word.text, &hyp[j - 1].text);
            diagonal = row[j];
            row[j] = substituted.min(row[j] + 1.0).min(row[j - 1] + 1.0);
        }
    }
    let cost = |j: usize| {
        let end = if j == 0 { 0.0 } else { hyp[j - 1].t1 };
        row[j] + PER_SECOND * (end - last.t1).abs()
    };
    (0..=hyp.len())
        .min_by(|a, b| cost(*a).total_cmp(&cost(*b)))
        .unwrap_or(0)
}

/// Whisper's token timestamps are heuristic and can be missing (all zero) or
/// non-monotonic. If they look unusable, spread the words over the window in
/// proportion to their length instead.
pub fn sanitize_times(words: &mut [Word], audio_secs: f32) {
    let valid = !words.is_empty()
        && words.iter().all(|w| {
            w.t0.is_finite()
                && w.t1.is_finite()
                && w.t0 >= 0.0
                && w.t1 >= w.t0
                && w.t1 <= audio_secs + 0.75
        })
        && words.windows(2).all(|p| p[1].t0 + 0.05 >= p[0].t0)
        && words.last().is_some_and(|w| w.t1 > 0.0);
    if valid {
        return;
    }
    let total: f32 = words
        .iter()
        .map(|w| w.text.chars().count().max(1) as f32)
        .sum();
    if total <= 0.0 {
        return;
    }
    let mut at = 0.0f32;
    for w in words.iter_mut() {
        let span = audio_secs * (w.text.chars().count().max(1) as f32 / total);
        w.t0 = at;
        at += span;
        w.t1 = at;
    }
}

fn is_sentence_mark(c: char) -> bool {
    matches!(
        c,
        '.' | '?' | '!' | '\u{2026}' | '\u{3002}' | '\u{FF1F}' | '\u{FF01}'
    )
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end()
        .chars()
        .next_back()
        .is_some_and(is_sentence_mark)
}

/// A word that really ends a sentence. Short tokens such as "p.", "1." or
/// "Dr." (abbreviations, list numbers) do not count.
pub fn is_sentence_break(word: &str) -> bool {
    if !ends_sentence(word) {
        return false;
    }
    let letters = word.chars().filter(|c| c.is_alphabetic()).count();
    // CJK sentences are short in characters; one is enough there.
    let min = if word.chars().any(is_cjk) { 1 } else { 3 };
    letters >= min
}

/// The punctuation at the end of `word` ("forest," -> ",").
fn trailing_marks(word: &str) -> &str {
    let text = word.trim_end_matches(|c: char| !c.is_alphanumeric());
    &word[text.len()..]
}

fn lowercase_first(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        // Keep ALL-CAPS words (acronyms) and the English "I", "I'm" untouched.
        Some(c)
            if c.is_uppercase()
                && chars.clone().next().is_some_and(char::is_alphabetic)
                && chars.clone().any(char::is_lowercase) =>
        {
            c.to_lowercase().chain(chars).collect()
        }
        _ => word.to_string(),
    }
}

/// Result of feeding one hypothesis.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Update {
    /// Words to add to the caption. Everything returned earlier stays as it is.
    pub new_words: Vec<CaptionWord>,
    /// The audio up to about here (window-relative seconds) is not needed any
    /// more. Cut it there, or at a better spot nearby, and tell [`StreamState::cut`].
    pub cut_secs: Option<f32>,
}

pub struct StreamState {
    /// Shown words whose audio may still be in the window. Times are relative to the
    /// start of the window, so they are negative for audio that was cut.
    shown: Vec<Word>,
    /// The last shown words, including those whose audio is gone.
    recent: Vec<String>,
    /// What the previous pass heard after the shown words.
    prev: Vec<Word>,
    max_window_secs: f32,
}

impl StreamState {
    /// `max_window_secs`: cut the audio when it is longer than this, even if the
    /// speaker never pauses.
    pub fn new(max_window_secs: f32) -> Self {
        Self {
            shown: Vec::new(),
            recent: Vec::new(),
            prev: Vec::new(),
            max_window_secs,
        }
    }

    /// Forget everything (a new utterance starts).
    pub fn reset(&mut self) {
        *self = Self::new(self.max_window_secs);
    }

    pub fn is_empty(&self) -> bool {
        self.recent.is_empty() && self.prev.is_empty()
    }

    /// Did the last shown word end a sentence?
    pub fn sentence_ended(&self) -> bool {
        self.recent.last().is_some_and(|w| ends_sentence(w))
    }

    /// Words at the start of `hyp` that echo the last shown words, when the audio
    /// of those was already cut. A single word is only taken for an echo if it is
    /// a mere sliver; people do repeat words.
    fn echo_len(&self, hyp: &[Word]) -> usize {
        let sliver = hyp
            .first()
            .zip(self.recent.last())
            .is_some_and(|(h, r)| h.t1 < 0.3 && norm(r).ends_with(&norm(&h.text)));
        (2..=ECHO_WORDS)
            .rev()
            .find(|&k| {
                hyp.len() >= k
                    && self.recent.len() >= k
                    && hyp[..k]
                        .iter()
                        .zip(&self.recent[self.recent.len() - k..])
                        .all(|(h, r)| norm(&h.text) == norm(r))
            })
            .unwrap_or(usize::from(sliver))
    }

    /// Appends `word` to the caption.
    fn show(&mut self, word: Word, out: &mut Vec<CaptionWord>) {
        let last = self.recent.last();
        let spaceless = |w: &str, end: bool| {
            let c = if end {
                w.chars().next_back()
            } else {
                w.chars().next()
            };
            c.is_some_and(is_cjk)
        };
        let new_line = last.is_some_and(|l| is_sentence_break(l));
        out.push(CaptionWord {
            text: word.text.clone(),
            glued: last.is_some_and(|l| spaceless(l, true) || spaceless(&word.text, false)),
            new_line,
        });
        self.recent.push(word.text.clone());
        let excess = self.recent.len().saturating_sub(ECHO_WORDS);
        self.recent.drain(..excess);
        self.shown.push(word);
    }

    /// Feed the latest hypothesis for the current audio window (`audio_secs` long).
    ///
    /// `trailing_silence` is where (window-relative seconds) the silence at the
    /// very end of the audio began, if there is one of at least [`PAUSE_SECS`].
    /// Then the speaker has stopped, every word is complete, and all are shown.
    pub fn update(
        &mut self,
        mut hyp: Vec<Word>,
        audio_secs: f32,
        trailing_silence: Option<f32>,
    ) -> Update {
        let pause = trailing_silence.filter(|s| audio_secs - s >= PAUSE_SECS);
        // Lone dashes, notes and the like are not words.
        hyp.retain(|w| !norm(&w.text).is_empty());
        sanitize_times(&mut hyp, audio_secs);

        // Skip what is already on screen.
        let known = already_shown(&self.shown, &hyp);
        // A full stop or comma often turns up only when the next word is heard.
        let late_marks = match (known.checked_sub(1).map(|i| &hyp[i]), self.recent.last()) {
            (Some(h), Some(r)) if norm(&h.text) == norm(r) && trailing_marks(r).is_empty() => {
                trailing_marks(&h.text).to_string()
            }
            _ => String::new(),
        };
        hyp.drain(..known);
        if self.shown.is_empty() {
            let echo = self.echo_len(&hyp);
            hyp.drain(..echo);
        }

        let agreed = common_prefix_len(&self.prev, &hyp);
        let ready = if pause.is_some() {
            hyp.len()
        } else {
            hyp.iter()
                .enumerate()
                .take_while(|(i, w)| {
                    let age = audio_secs - w.t1;
                    (*i < agreed && age >= AGREE_MIN_AGE) || age >= GIVE_UP_AGE
                })
                .count()
        };

        let mut new_words = Vec::new();
        if !late_marks.is_empty() && (ready > 0 || pause.is_some()) {
            if let Some(last) = self.recent.last_mut() {
                last.push_str(&late_marks);
            }
            new_words.push(CaptionWord {
                text: late_marks,
                glued: true,
                new_line: false,
            });
        }
        let rest = hyp.split_off(ready);
        let last_heard = rest.is_empty() && pause.is_none();
        let count = hyp.len();
        for (i, mut word) in hyp.into_iter().enumerate() {
            // Whisper capitalises the start of every window, and ends every window
            // with a full stop. Neither means anything in the middle of a sentence.
            if i == 0 && known == 0 && self.recent.last().is_some_and(|w| !ends_sentence(w)) {
                word.text = lowercase_first(&word.text);
            }
            if last_heard && i + 1 == count {
                let keep = word.text.len() - trailing_marks(&word.text).len();
                word.text.truncate(keep);
            }
            self.show(word, &mut new_words);
        }
        self.prev = rest;

        let cut_secs = match pause {
            // Late in the silence: the quiet end of a word can pass for silence.
            Some(_) => Some(audio_secs - 0.3),
            None if audio_secs > self.max_window_secs => self.shown.last().and_then(|last| {
                let target = last.t1 - OVERLAP_SECS;
                let word = self.shown.iter().rev().find(|w| w.t1 <= target)?;
                Some(word.t1)
            }),
            None => None,
        }
        .filter(|cut| *cut > 0.0);
        Update {
            new_words,
            cut_secs,
        }
    }

    /// `secs` of audio were removed from the start of the window.
    pub fn cut(&mut self, secs: f32) {
        if self.shown.last().is_some_and(|w| w.t1 <= secs) {
            self.shown.clear();
        }
        // The times are not accurate enough to tell which words are still audible,
        // so keep them all (within reason) and let the alignment find out.
        let excess = self.shown.len().saturating_sub(MAX_SHOWN);
        self.shown.drain(..excess);
        for w in self.shown.iter_mut().chain(&mut self.prev) {
            w.t0 -= secs;
            w.t1 -= secs;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No pause at the end of the audio (the speaker is still talking).
    const TALKING: Option<f32> = None;

    /// A [`StreamState`] plus the caption it has produced so far.
    struct Caption {
        state: StreamState,
        text: String,
    }

    impl Caption {
        fn new() -> Self {
            Self {
                state: StreamState::new(12.0),
                text: String::new(),
            }
        }

        /// Feeds a pass and makes the cut it asks for. Returns the whole caption.
        fn pass(&mut self, hyp: Vec<Word>, secs: f32, silence: Option<f32>) -> &str {
            let update = self.state.update(hyp, secs, silence);
            for word in &update.new_words {
                word.append_to(&mut self.text);
            }
            if let Some(cut) = update.cut_secs {
                self.state.cut(cut);
            }
            &self.text
        }

        /// The speaker says `text` (after what was heard before) and pauses.
        fn say(&mut self, text: &str) -> &str {
            let end = text.split_whitespace().count() as f32 * 0.4;
            self.pass(words(text), end + 1.0, Some(end))
        }
    }

    /// Words spaced 0.4 s apart starting at `start`.
    fn words_at(text: &str, start: f32) -> Vec<Word> {
        text.split_whitespace()
            .enumerate()
            .map(|(i, w)| {
                let t = start + i as f32 * 0.4;
                Word::new(w, t, t + 0.35)
            })
            .collect()
    }

    fn words(text: &str) -> Vec<Word> {
        words_at(text, 0.0)
    }

    #[test]
    fn a_word_is_shown_once_two_passes_agree_on_it() {
        let mut c = Caption::new();
        assert_eq!(c.pass(words("hello this is"), 1.6, TALKING), "");
        assert_eq!(
            c.pass(words("hello this is a"), 2.0, TALKING),
            "hello this is"
        );
    }

    #[test]
    fn a_word_still_being_spoken_is_not_shown_even_if_two_passes_agree() {
        let mut c = Caption::new();
        c.pass(words("hello this"), 0.8, TALKING);
        assert_eq!(c.pass(words("hello this"), 0.9, TALKING), "hello");
    }

    #[test]
    fn a_misheard_word_that_is_corrected_never_reaches_the_screen() {
        let mut c = Caption::new();
        c.pass(words("na wiosce"), 1.2, TALKING);
        assert_eq!(c.pass(words("na żywo"), 1.6, TALKING), "na");
        assert_eq!(c.pass(words("na żywo dzisiaj"), 2.0, TALKING), "na żywo");
    }

    #[test]
    fn shown_words_stay_when_later_passes_reword_them() {
        let mut c = Caption::new();
        c.pass(words("hello this is a test"), 2.4, TALKING);
        c.pass(words("hello this is a test of"), 2.8, TALKING);
        assert_eq!(c.text, "hello this is a test");
        // the same audio, now worded differently, plus two new words
        let reworded = "jello miss is the test of it";
        c.pass(words(reworded), 3.2, TALKING);
        c.pass(words(reworded), 3.6, TALKING);
        assert_eq!(c.text, "hello this is a test of it");
    }

    #[test]
    fn wrong_timestamps_neither_lose_nor_repeat_words() {
        // the passes agree on the words, but the times are off by up to a second
        for shift in [-0.9, -0.5, 0.5, 0.9f32] {
            let mut c = Caption::new();
            c.pass(words("one two three four five"), 2.4, TALKING);
            c.pass(words("one two three four five"), 2.8, TALKING);
            let mut moved = words("one two three four five six seven");
            for w in &mut moved {
                w.t0 = (w.t0 + shift).max(0.0);
                w.t1 = (w.t1 + shift).max(0.1);
            }
            c.pass(moved.clone(), 5.0, TALKING);
            c.pass(moved, 5.0, TALKING);
            assert_eq!(c.text, "one two three four five six seven", "{shift}");
        }
    }

    #[test]
    fn a_word_split_differently_by_a_later_pass_is_not_shown_twice() {
        let mut c = Caption::new();
        c.pass(words("we can do it to day"), 3.0, TALKING);
        c.pass(words("we can do it to day"), 3.0, TALKING);
        let merged = vec![
            Word::new("we", 0.0, 0.35),
            Word::new("can", 0.4, 0.75),
            Word::new("do", 0.8, 1.15),
            Word::new("it", 1.2, 1.55),
            Word::new("today", 1.6, 2.35),
            Word::new("or", 2.4, 2.7),
            Word::new("tomorrow", 2.8, 3.2),
        ];
        c.pass(merged.clone(), 4.0, TALKING);
        c.pass(merged, 4.0, TALKING);
        assert_eq!(c.text, "we can do it to day or tomorrow");
    }

    #[test]
    fn old_words_are_shown_even_if_the_passes_never_agree() {
        let mut c = Caption::new();
        c.pass(
            words("one two three four five six seven eight"),
            4.5,
            TALKING,
        );
        assert!(c.text.starts_with("one two"), "{}", c.text);
        assert!(!c.text.contains("five"), "{}", c.text);
    }

    #[test]
    fn a_pause_shows_every_word_and_cuts_inside_the_silence() {
        let mut s = StreamState::new(12.0);
        let u = s.update(words("alpha beta gamma delta"), 3.2, Some(2.0));
        assert_eq!(u.new_words.len(), 4);
        let cut = u.cut_secs.expect("cut during the pause");
        assert!(cut > 2.0 && cut < 3.1, "{cut}");
        // too short a silence is not a pause
        let mut s = StreamState::new(12.0);
        let u = s.update(words("alpha beta"), 1.5, Some(1.2));
        assert_eq!(u.cut_secs, None);
    }

    #[test]
    fn speech_after_a_pause_continues_the_caption() {
        let mut c = Caption::new();
        c.say("alpha beta");
        assert_eq!(c.say("gamma delta"), "alpha beta gamma delta");
    }

    #[test]
    fn a_long_window_is_cut_inside_the_shown_words() {
        let mut s = StreamState::new(12.0);
        let text: Vec<String> = (1..=35).map(|i| format!("w{i}")).collect();
        let hyp = words(&text.join(" "));
        assert_eq!(s.update(hyp[..12].to_vec(), 5.0, TALKING).cut_secs, None);
        let cut = s.update(hyp, 14.2, TALKING).cut_secs.expect("cut");
        let end = s.shown.last().unwrap().t1;
        assert!((2.5..4.0).contains(&(end - cut)), "{cut} {end}");
        // the overlap lets the next pass be aligned
        s.cut(cut);
        assert!(s.shown[0].t0 < 0.0 && s.shown.last().unwrap().t1 > 2.0);
    }

    #[test]
    fn an_echo_of_audio_that_was_cut_is_dropped() {
        let mut c = Caption::new();
        c.say("mówię powoli żeby sprawdzić czy");
        let sliver = vec![Word::new("czy", 0.0, 0.1), Word::new("podpisy", 0.3, 0.8)];
        c.pass(sliver, 1.8, Some(0.8));
        assert_eq!(c.text, "mówię powoli żeby sprawdzić czy podpisy");
        c.say("czy podpisy działają");
        assert!(c.text.ends_with("czy podpisy działają"), "{}", c.text);
        assert_eq!(c.text.matches("podpisy").count(), 1, "{}", c.text);
    }

    #[test]
    fn genuinely_repeated_words_are_kept() {
        let mut c = Caption::new();
        c.say("no no way no");
        assert_eq!(c.text, "no no way no");
        c.say("no");
        assert_eq!(c.text, "no no way no no");
    }

    #[test]
    fn a_full_stop_at_the_edge_of_the_audio_is_not_trusted() {
        let mut c = Caption::new();
        // Whisper ends every window with a full stop
        c.pass(words("we live in the forest."), 2.6, TALKING);
        c.pass(words("we live in the forest."), 2.6, TALKING);
        assert_eq!(c.text, "we live in the forest");
        c.pass(words("we live in the forest and we like it."), 4.0, TALKING);
        c.pass(words("we live in the forest and we like it."), 4.0, TALKING);
        assert_eq!(c.text, "we live in the forest and we like it");
    }

    #[test]
    fn punctuation_heard_late_is_added_to_the_shown_word() {
        let mut c = Caption::new();
        c.pass(words("we live in the forest."), 2.6, TALKING);
        c.pass(words("we live in the forest."), 2.6, TALKING);
        let more = "we live in the forest. Many people do";
        c.pass(words(more), 4.0, TALKING);
        c.pass(words(more), 4.0, TALKING);
        assert_eq!(c.text, "we live in the forest.\nMany people do");
        // at the end of speech the full stop is real
        let mut c = Caption::new();
        c.pass(words("that is all."), 1.8, TALKING);
        c.pass(words("that is all."), 1.8, TALKING);
        assert_eq!(c.text, "that is all");
        assert_eq!(
            c.pass(words("that is all."), 2.4, Some(1.2)),
            "that is all."
        );
        assert!(c.state.sentence_ended());
    }

    #[test]
    fn a_new_window_in_the_middle_of_a_sentence_is_not_capitalised() {
        let mut c = Caption::new();
        c.say("pogoda i świeci");
        assert_eq!(c.say("Słońce dziś."), "pogoda i świeci słońce dziś.");
        assert_eq!(
            c.say("Jutro też"),
            "pogoda i świeci słońce dziś.\nJutro też"
        );
        assert_eq!(lowercase_first("I'm"), "I'm");
        assert_eq!(lowercase_first("NASA"), "NASA");
    }

    #[test]
    fn a_finished_sentence_is_followed_by_a_new_line() {
        assert_eq!(
            Caption::new().say("to jest test. Dzisiaj jest ładnie"),
            "to jest test.\nDzisiaj jest ładnie"
        );
        assert_eq!(
            Caption::new().say("co robisz? nic! dobrze"),
            "co robisz?\nnic!\ndobrze"
        );
        // abbreviations and numbers do not end a sentence
        let text = "pan dr. Kowalski kupił 3. książkę";
        assert_eq!(Caption::new().say(text), text);
    }

    #[test]
    fn cjk_words_are_joined_without_spaces() {
        let mut c = Caption::new();
        let hyp = vec![Word::new("字幕。", 0.0, 0.5), Word::new("テスト", 0.5, 1.0)];
        assert_eq!(c.pass(hyp, 2.0, Some(1.0)), "字幕。\nテスト");
        let mut c = Caption::new();
        let hyp = vec![Word::new("字", 0.0, 0.5), Word::new("幕", 0.5, 1.0)];
        assert_eq!(c.pass(hyp, 2.0, Some(1.0)), "字幕");
    }

    #[test]
    fn unusable_timestamps_fall_back_to_proportional_spacing() {
        let mut w = vec![
            Word::new("aa", 0.0, 0.0),
            Word::new("bbbb", 0.0, 0.0),
            Word::new("cc", 0.0, 0.0),
        ];
        sanitize_times(&mut w, 4.0);
        assert!((w[0].t1 - 1.0).abs() < 1e-4);
        assert!((w[1].t0 - 1.0).abs() < 1e-4 && (w[1].t1 - 3.0).abs() < 1e-4);
        assert!((w[2].t1 - 4.0).abs() < 1e-4);
        let mut good = words("a b c");
        let before = good.clone();
        sanitize_times(&mut good, 2.0);
        assert_eq!(good, before);
    }

    #[test]
    fn reset_starts_a_new_utterance() {
        let mut c = Caption::new();
        c.say("hello there");
        assert!(!c.state.is_empty());
        c.state.reset();
        assert!(c.state.is_empty());
        c.text.clear();
        assert_eq!(c.say("New start"), "New start");
    }

    #[test]
    fn empty_and_blank_hypotheses_are_harmless() {
        let mut c = Caption::new();
        assert_eq!(c.pass(vec![], 1.0, TALKING), "");
        let blank = vec![Word::new("  ", 0.0, 0.1), Word::new("-", 0.1, 0.2)];
        assert_eq!(c.pass(blank, 1.0, Some(0.2)), "");
    }

    // ---------------------------------------------------------------- simulation

    /// Deterministic pseudo-random numbers in 0..1.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32) / (u32::MAX >> 1) as f32
        }
    }

    /// A noisy recogniser with inaccurate timestamps: words within the last second
    /// are often wrong, older ones sometimes. The speaker pauses for 1.5 s after
    /// `pause_after` words (if given). In the end every spoken word must be in the
    /// caption exactly once and in order (possibly misheard).
    fn simulate(pause_after: Option<usize>, seed: u64) -> Result<(), String> {
        const WORDS: usize = 100;
        // dissimilar words, like real ones
        let truth = |i: usize| {
            let letter = |n: usize| char::from(b'a' + (n % 26) as u8);
            let text: String = [i * 7, i * 11 + 3, i * 17 + 5, i * 5 + i / 26]
                .map(letter)
                .iter()
                .collect();
            format!("{text}{i}")
        };
        let times = |i: usize| {
            let shift = if pause_after.is_some_and(|n| i >= n) {
                1.5
            } else {
                0.0
            };
            let t0 = i as f32 * 0.35 + shift;
            (t0, t0 + 0.3)
        };
        let mut rng = Lcg(seed);
        let mut c = Caption::new();
        let mut start = 0.0f32; // absolute time where the audio window starts
        let mut now = 1.0f32;
        while now < 40.0 {
            let spoken: Vec<usize> = (0..WORDS).filter(|i| times(*i).1 <= now).collect();
            let drift = (rng.next() - 0.5) * 0.5;
            let hyp: Vec<Word> = spoken
                .iter()
                .filter(|i| (times(**i).0 + times(**i).1) / 2.0 > start)
                .map(|&i| {
                    let (t0, t1) = times(i);
                    let wrong = rng.next() < if now - t1 < 1.0 { 0.3 } else { 0.05 };
                    let text = if wrong { format!("zle{i}") } else { truth(i) };
                    let at = |t: f32| (t - start + drift).clamp(0.0, now - start);
                    Word::new(&text, at(t0), at(t1))
                })
                .collect();
            let last_end = spoken.last().map_or(0.0, |i| times(*i).1);
            let silence = (now - last_end >= PAUSE_SECS).then_some((last_end - start).max(0.0));
            let update = c.state.update(hyp, now - start, silence);
            for word in &update.new_words {
                word.append_to(&mut c.text);
            }
            if let Some(cut) = update.cut_secs {
                c.state.cut(cut);
                start += cut;
            }
            now += 0.4;
        }
        let numbers: Vec<usize> = c
            .text
            .split_whitespace()
            .map(|w| {
                let digits = w.trim_start_matches(|ch: char| !ch.is_ascii_digit());
                digits.parse().unwrap()
            })
            .collect();
        if numbers == (0..WORDS).collect::<Vec<_>>() {
            Ok(())
        } else {
            Err(format!("seed {seed}: {}", c.text))
        }
    }

    #[test]
    fn a_noisy_recogniser_neither_loses_nor_repeats_words() {
        let mut failures = Vec::new();
        for pause_after in [None, Some(8), Some(15), Some(50)] {
            for seed in 1..=50 {
                failures.extend(simulate(pause_after, seed).err());
            }
        }
        assert!(
            failures.is_empty(),
            "{} failed: {}",
            failures.len(),
            failures[..failures.len().min(4)].join(
                "
"
            )
        );
    }
}
