//! Extracts commands delimited by start/end phrases from final transcript segments (port of v1 CommandDetector).

use crate::clock::{Ns, secs};
use crate::model::{Command, DiscardReason, Segment};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// One normalized token plus the original text around it, so prompts are sliced exactly at token boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextUnit {
    pub norm: String,
    /// Whitespace and opening punctuation before the token.
    pub leading: String,
    /// The token as written plus trailing punctuation attached to it.
    pub original: String,
}

fn is_apostrophe(c: char) -> bool {
    c == '\'' || c == '\u{2019}'
}

/// Lowercase, strip diacritics and width/compatibility forms, keep letters and digits only.
pub fn fold(s: &str) -> String {
    s.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

pub fn units(text: &str) -> Vec<TextUnit> {
    let mut out = Vec::new();
    let (mut leading, mut token, mut trailing) = (String::new(), String::new(), String::new());

    fn finish(
        out: &mut Vec<TextUnit>,
        leading: &mut String,
        token: &mut String,
        trailing: &mut String,
    ) {
        if token.is_empty() {
            return;
        }
        let norm = fold(token);
        if norm.is_empty() {
            leading.push_str(token);
            leading.push_str(trailing);
        } else {
            out.push(TextUnit {
                norm,
                leading: std::mem::take(leading),
                original: format!("{token}{trailing}"),
            });
        }
        token.clear();
        trailing.clear();
    }

    for ch in text.chars() {
        if ch.is_alphanumeric() || (is_apostrophe(ch) && !token.is_empty() && trailing.is_empty()) {
            if !trailing.is_empty() {
                finish(&mut out, &mut leading, &mut token, &mut trailing);
            }
            token.push(ch);
        } else if ch.is_whitespace() {
            finish(&mut out, &mut leading, &mut token, &mut trailing);
            trailing.clear();
            leading.push(ch);
        } else if is_combining_mark(ch) && !token.is_empty() {
            // Decomposed accents belong to the letter before them.
            if trailing.is_empty() {
                token.push(ch)
            } else {
                trailing.push(ch)
            }
        } else if token.is_empty() {
            leading.push(ch);
        } else {
            trailing.push(ch);
        }
    }
    finish(&mut out, &mut leading, &mut token, &mut trailing);
    out
}

pub fn tokens(text: &str) -> Vec<String> {
    units(text).into_iter().map(|u| u.norm).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct DetectorConfig {
    pub start: Vec<Vec<String>>,
    pub end: Vec<Vec<String>>,
    pub cancel: Vec<Vec<String>>,
    pub capture_timeout: Ns,
    pub max_gap: Ns,
    pub max_chars: usize,
    pub idle_tail_tokens: usize,
    pub idle_tail_ttl: Ns,
    /// The assistant's names (aliases). In a phrase, the word "zora" or any of these names is a name slot:
    /// it matches every configured name and their sound-alikes ("zara", "zura", "sora" for "zora"), because
    /// speech engines rarely spell a made-up name right and not everyone pronounces the same name.
    pub names: Vec<String>,
    /// Shorter phrases that work only in the follow-up window after a job asked a question ("Zora", "do it").
    pub follow_up_start: Vec<Vec<String>>,
    pub follow_up_end: Vec<Vec<String>>,
    /// End phrases for a conversational turn ("answer me"): the command asks for an answer, not an action.
    pub answer_end: Vec<Vec<String>>,
    /// Commands complete in themselves ("Zora, stop recording"): said on their own, they run with no end phrase.
    /// The command text is the phrase without the name.
    pub direct: Vec<Vec<String>>,
}

/// Whether a transcribed token is a sound-alike of `name`: same word after folding a leading s→z, doubled
/// letters and a trailing h, or one edit away from it with the same first letter.
pub fn name_like(token: &str, name: &str) -> bool {
    fn shape(w: &str) -> Vec<char> {
        let mut out: Vec<char> = Vec::new();
        for (i, c) in w.chars().enumerate() {
            let c = if i == 0 && c == 's' { 'z' } else { c };
            if out.last() != Some(&c) {
                out.push(c);
            }
        }
        if out.len() > 3 && out.last() == Some(&'h') {
            out.pop();
        }
        out
    }
    let (a, b) = (shape(token), shape(name));
    if a == b {
        return true;
    }
    if a.len() < 3 || a.first() != b.first() || a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    // Levenshtein distance <= 1.
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        if short.len() == long.len() {
            i += 1;
        }
        j += 1;
    }
    edits + (long.len() - j) + (short.len() - i) <= 1
}

impl DetectorConfig {
    pub fn with_names(mut self, names: &[String]) -> Self {
        self.names = names
            .iter()
            .map(|n| fold(n))
            .filter(|n| !n.is_empty())
            .collect();
        self
    }

    pub fn with_follow_up(mut self, start: &[String], end: &[String]) -> Self {
        self.follow_up_start = phrases(start);
        self.follow_up_end = phrases(end);
        self
    }

    pub fn with_direct(mut self, direct: &[String]) -> Self {
        self.direct = phrases(direct);
        self
    }

    pub fn with_answer_end(mut self, end: &[String]) -> Self {
        self.answer_end = phrases(end);
        self
    }

    /// First (earliest) match of any phrase in a token sequence, including fused tokens
    /// (e.g. "heyzora", "answered mizora", "ansermi zora"). On equal start index, prefers the longer span
    /// so "answer me zora" consumes the name instead of leaving it behind after "answer me".
    pub fn find(&self, toks: &[&str], phrases: &[Vec<String>]) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for phrase in phrases {
            if phrase.is_empty() {
                continue;
            }
            let has_name = phrase.iter().any(|p| self.is_name_slot(p));
            for i in 0..toks.len() {
                if best.is_some_and(|(b_start, _)| i > b_start) {
                    break;
                }
                if let Some(end) = self.match_phrase_at(toks, i, phrase, has_name)
                    && best
                        .is_none_or(|(b_start, b_end)| i < b_start || (i == b_start && end > b_end))
                {
                    best = Some((i, end));
                    break;
                }
            }
        }
        best
    }

    /// Whether `text` contains any start phrase (used on live, unfinished transcripts for early feedback only).
    pub fn mentions_start(&self, text: &str) -> bool {
        let owned = tokens(text);
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        self.find(&refs, &self.start).is_some()
    }

    fn match_phrase_at(
        &self,
        toks: &[&str],
        start: usize,
        phrase: &[String],
        has_name: bool,
    ) -> Option<usize> {
        self.match_phrase_rec(toks, start, phrase, 0, has_name)
    }

    fn match_phrase_rec(
        &self,
        toks: &[&str],
        ti: usize,
        phrase: &[String],
        pi: usize,
        has_name: bool,
    ) -> Option<usize> {
        if pi == phrase.len() {
            return ti.checked_sub(1);
        }
        if ti >= toks.len() {
            return None;
        }
        let tok = toks[ti];
        let p = &phrase[pi];
        let mut best: Option<usize> = None;
        let mut try_branch = |end: Option<usize>| {
            if let Some(e) = end
                && best.is_none_or(|b| e > b)
            {
                best = Some(e);
            }
        };

        // 1. Single token match (exact, name slot, or name-anchored "answer"/"me" STT variants).
        if self.token_matches_in_phrase(tok, p, has_name) {
            try_branch(self.match_phrase_rec(toks, ti + 1, phrase, pi + 1, has_name));
        }

        // 2. Two phrase words fused into one token: `[word, name]` ("heyzora", "mizora", "itzora")
        //    or `["answer", "me"]` ("ansermi", "answerme").
        if pi + 1 < phrase.len() {
            if self.is_name_slot(&phrase[pi + 1]) && self.fused_word_name(tok, p) {
                try_branch(self.match_phrase_rec(toks, ti + 1, phrase, pi + 2, has_name));
            }
            if p == "answer" && phrase[pi + 1] == "me" && fused_answer_me(tok) {
                try_branch(self.match_phrase_rec(toks, ti + 1, phrase, pi + 2, has_name));
            }
        }

        // 3. Three phrase words fused into one token: `["answer", "me", name]` ("ansermizora").
        if pi + 2 < phrase.len()
            && p == "answer"
            && phrase[pi + 1] == "me"
            && self.is_name_slot(&phrase[pi + 2])
            && self.fused_answer_me_name(tok)
        {
            try_branch(self.match_phrase_rec(toks, ti + 1, phrase, pi + 3, has_name));
        }

        best
    }

    /// "hazora", "heyzora", "anova", "mizora", "itzora": a short word fused onto a name by the speech engine.
    fn fused_word_name(&self, token: &str, word: &str) -> bool {
        let prefixes: &[&str] = match word {
            "hey" | "hay" | "hi" => &["hey", "hay", "hei", "he", "ha", "hi", "a"],
            "okay" | "ok" => &["okay", "okey", "ok", "oke"],
            "me" => &["me", "mi", "my"],
            "it" => &["it"],
            "to" => &["to"],
            _ => return false,
        };
        prefixes.iter().any(|p| {
            token
                .strip_prefix(p)
                .is_some_and(|rest| rest.len() >= 3 && self.matches_name(rest))
        })
    }

    fn fused_answer_me_name(&self, token: &str) -> bool {
        const PREFIXES: &[&str] = &[
            "answerme",
            "answermi",
            "answermy",
            "anserme",
            "ansermi",
            "ansermy",
            "answeredme",
            "answeredmi",
        ];
        PREFIXES.iter().any(|p| {
            token
                .strip_prefix(p)
                .is_some_and(|rest| rest.len() >= 3 && self.matches_name(rest))
        })
    }

    fn token_matches_in_phrase(&self, t: &str, p: &str, has_name: bool) -> bool {
        if t == p || (self.is_name_slot(p) && self.matches_name(t)) {
            return true;
        }
        // Only allow tense/phonetic slips of "answer"/"me" when the phrase also carries the assistant's name,
        // so ordinary questions ("has John answered me yet?") don't end a capture early.
        if has_name {
            if p == "answer" && matches!(t, "answered" | "answers" | "anser" | "ansered") {
                return true;
            }
            if p == "me" && t == "mi" {
                return true;
            }
        }
        false
    }

    fn is_name_slot(&self, phrase_token: &str) -> bool {
        phrase_token == "zora" || self.names.iter().any(|n| n == phrase_token)
    }

    fn matches_name(&self, token: &str) -> bool {
        token == "zora" && self.names.is_empty() || self.names.iter().any(|n| name_like(token, n))
    }

    pub fn new(
        start: &[String],
        end: &[String],
        cancel: &[String],
        capture_timeout: f64,
        max_gap: f64,
        max_chars: usize,
    ) -> Self {
        DetectorConfig {
            start: phrases(start),
            end: phrases(end),
            cancel: phrases(cancel),
            capture_timeout: secs(capture_timeout),
            max_gap: secs(max_gap),
            max_chars,
            idle_tail_tokens: 6,
            idle_tail_ttl: secs(3.0),
            names: vec!["zora".into()],
            follow_up_start: vec![],
            follow_up_end: vec![],
            answer_end: vec![],
            direct: vec![],
        }
    }
}

fn phrases(list: &[String]) -> Vec<Vec<String>> {
    list.iter()
        .map(|p| tokens(p))
        .filter(|t| !t.is_empty())
        .collect()
}

/// "ansermi", "answerme", "answermi": STT fusion of "answer me". None of these are real English words.
fn fused_answer_me(token: &str) -> bool {
    ["answer", "answered", "anser"].iter().any(|stem| {
        token
            .strip_prefix(stem)
            .is_some_and(|rest| matches!(rest, "me" | "mi" | "my"))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectorOutput {
    CaptureStarted {
        at: Ns,
    },
    Command(Command),
    Discarded(DiscardReason),
    /// A cancel phrase ("stop it, Zora") with no capture open: stop the most recent running job.
    StopRunning,
}

#[derive(Debug, Clone)]
struct Unit {
    text: TextUnit,
    time: Ns,
}

#[derive(Debug, Clone)]
pub struct CommandDetector {
    pub config: DetectorConfig,
    units: Vec<Unit>,
    capturing: bool,
    capture_start: Ns,
    last_activity: Ns,
    next_id: u64,
    /// The follow-up window `[from, until]` (segment times) after a job asked a question.
    follow_up: Option<(Ns, Ns, String)>,
    /// The open capture started inside the follow-up window: "do it" ends it, and its command is a follow-up.
    capture_follow_up: Option<String>,
}

impl CommandDetector {
    pub fn new(config: DetectorConfig) -> Self {
        CommandDetector {
            config,
            units: Vec::new(),
            capturing: false,
            capture_start: 0,
            last_activity: Ns::MIN / 2,
            next_id: 0,
            follow_up: None,
            capture_follow_up: None,
        }
    }

    /// A job finished: until `until`, speech from `from` on may carry on the conversation with the shorter phrases.
    /// `context` names that job, so the reply goes back to its agent and session.
    pub fn open_follow_up(&mut self, from: Ns, until: Ns, context: String) {
        if self.config.follow_up_start.is_empty() && self.config.follow_up_end.is_empty() {
            return;
        }
        self.follow_up = Some((from, until, context));
    }

    pub fn follow_up_open(&self) -> bool {
        self.follow_up.is_some()
    }

    fn in_follow_up(&self, t: Ns) -> bool {
        self.follow_up_context(t).is_some()
    }

    /// The job whose reply opened the window, when `t` falls inside it.
    fn follow_up_context(&self, t: Ns) -> Option<String> {
        self.follow_up
            .as_ref()
            .filter(|(from, until, _)| *from <= t && t <= *until)
            .map(|(_, _, c)| c.clone())
    }

    pub fn is_capturing(&self) -> bool {
        self.capturing
    }

    pub fn capture_started_at(&self) -> Option<Ns> {
        self.capturing.then_some(self.capture_start)
    }

    pub fn feed(&mut self, seg: &Segment) -> Vec<DetectorOutput> {
        let mut out = Vec::new();
        if self.capturing && seg.start - self.last_activity > self.config.max_gap {
            out.extend(self.abort(DiscardReason::Gap));
        }
        if !self.capturing
            && let Some(last) = self.units.last()
            && seg.start - last.time > self.config.idle_tail_ttl
        {
            self.units.clear();
        }
        let mut parts = units(&seg.text);
        // Said on its own after a pause, "Do it." often loses its first word. In a follow-up turn a segment
        // that is only "it" can't be anything else.
        if self.capturing
            && self.capture_follow_up.is_some()
            && parts.len() == 1
            && parts[0].norm == "it"
        {
            parts = units("Do it.");
        }
        // Outside a capture, a direct phrase said on its own ("Zora, stop recording.") is a command already. The same
        // rule as for cancel below keeps it from firing inside ordinary talk.
        if !self.capturing {
            let norms: Vec<&str> = parts.iter().map(|u| u.norm.as_str()).collect();
            if let Some((first, last)) = self.config.find(&norms, &self.config.direct)
                && last + 1 == norms.len()
                && first <= 2
                && self.config.find(&norms, &self.config.start).is_none()
            {
                let text = norms[first..=last]
                    .iter()
                    .filter(|t| !self.config.matches_name(t))
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ");
                self.units.clear();
                self.last_activity = self.last_activity.max(seg.end);
                self.next_id += 1;
                out.push(DetectorOutput::Command(Command {
                    id: uuid::Uuid::new_v4().to_string(),
                    text,
                    capture_start: seg.start,
                    capture_end: seg.end,
                    follow_up: false,
                    answer: false,
                    context: None,
                }));
                return out;
            }
        }
        // Outside a capture, a cancel phrase said on its own ("Okay, stop it, Nova.") stops the running job.
        // It must end the utterance with at most two words before it, so ordinary talk ("we should stop Zora
        // from beeping") is not a stop.
        if !self.capturing {
            let norms: Vec<&str> = parts.iter().map(|u| u.norm.as_str()).collect();
            if let Some((first, last)) = self.config.find(&norms, &self.config.cancel)
                && last + 1 == norms.len()
                && first <= 2
                && self.config.find(&norms, &self.config.start).is_none()
            {
                self.units.clear();
                self.last_activity = self.last_activity.max(seg.end);
                out.push(DetectorOutput::StopRunning);
                return out;
            }
        }
        if !self.units.is_empty()
            && let Some(first) = parts.first_mut()
            && first.leading.is_empty()
        {
            first.leading = " ".into();
        }
        // Spread token times across the segment so a phrase start gets a sensible timestamp.
        let step = if parts.is_empty() {
            0
        } else {
            (seg.end - seg.start) / parts.len() as Ns
        };
        for (i, p) in parts.into_iter().enumerate() {
            self.units.push(Unit {
                text: p,
                time: seg.start + step * i as Ns,
            });
        }
        self.last_activity = self.last_activity.max(seg.end);
        out.extend(self.scan());
        out
    }

    /// Ends an open capture. When idle it only clears the tail.
    pub fn abort(&mut self, reason: DiscardReason) -> Vec<DetectorOutput> {
        let was = self.capturing;
        self.capturing = false;
        self.capture_follow_up = None;
        self.units.clear();
        if was {
            vec![DetectorOutput::Discarded(reason)]
        } else {
            vec![]
        }
    }

    pub fn tick(&mut self, now: Ns) -> Vec<DetectorOutput> {
        if self
            .follow_up
            .as_ref()
            .is_some_and(|(_, until, _)| now > *until)
            && self.capture_follow_up.is_none()
        {
            self.follow_up = None;
        }
        if !self.capturing {
            if let Some(last) = self.units.last()
                && now - last.time > self.config.idle_tail_ttl + secs(1.0)
            {
                self.units.clear();
            }
            return vec![];
        }
        if now - self.capture_start > self.config.capture_timeout {
            return self.abort(DiscardReason::Timeout);
        }
        if now - self.last_activity > self.config.max_gap {
            return self.abort(DiscardReason::Gap);
        }
        vec![]
    }

    fn scan(&mut self) -> Vec<DetectorOutput> {
        let mut out = Vec::new();
        loop {
            if !self.capturing {
                let start = self.first_match(&self.config.start).or_else(|| {
                    self.first_match(&self.config.follow_up_start)
                        .filter(|&(first, _)| self.in_follow_up(self.units[first].time))
                });
                let Some((first, last)) = start else {
                    let keep = self.config.idle_tail_tokens;
                    if self.units.len() > keep {
                        self.units.drain(..self.units.len() - keep);
                    }
                    return out;
                };
                self.capturing = true;
                self.capture_start = self.units[first].time;
                self.capture_follow_up = self.follow_up_context(self.capture_start);
                self.units.drain(..=last);
                out.push(DetectorOutput::CaptureStarted {
                    at: self.capture_start,
                });
                continue;
            }

            let (end, answer) = self.end_match();
            let cancel = self.first_match(&self.config.cancel);
            // A new wake phrase before any end/cancel phrase restarts the capture: the latest "Hey Zora" wins,
            // so a missed end phrase does not swallow everything said afterwards. A wake phrase that overlaps
            // an end phrase ("okay zora, do it") is part of that end phrase, not a restart.
            if let Some((r_first, r_last)) = self.first_match(&self.config.start)
                && end.is_none_or(|(e_first, _)| r_last < e_first)
                && cancel.is_none_or(|(c_first, _)| r_last < c_first)
            {
                self.capture_start = self.units[r_first].time;
                self.capture_follow_up = self.follow_up_context(self.capture_start);
                self.units.drain(..=r_last);
                out.push(DetectorOutput::CaptureStarted {
                    at: self.capture_start,
                });
                continue;
            }
            if let Some((c_first, c_last)) = cancel
                && end.is_none_or(|(e_first, _)| c_first < e_first)
            {
                self.capturing = false;
                self.capture_follow_up = None;
                self.units.drain(..=c_last);
                out.push(DetectorOutput::Discarded(DiscardReason::Cancelled));
                continue;
            }
            if let Some((e_first, e_last)) = end {
                let raw: String = self.units[..e_first]
                    .iter()
                    .map(|u| format!("{}{}", u.text.leading, u.text.original))
                    .collect();
                let text = clean(&raw);
                let end_time = self.units[e_last].time;
                let follow_up = std::mem::take(&mut self.capture_follow_up);
                if follow_up.is_some() {
                    // One turn per window: the next job's result opens it again.
                    self.follow_up = None;
                }
                self.capturing = false;
                self.units.drain(..=e_last);
                // Limits apply even when both delimiters arrive in one segment.
                // A bare "Zora, do it" in a follow-up window goes on: after a conversation it hands over what Zora
                // proposed, and the daemon discards it anywhere else.
                if text.is_empty() && (follow_up.is_none() || answer) {
                    out.push(DetectorOutput::Discarded(DiscardReason::Empty));
                } else if text.chars().count() > self.config.max_chars {
                    out.push(DetectorOutput::Discarded(DiscardReason::TooLong));
                } else if end_time - self.capture_start > self.config.capture_timeout {
                    out.push(DetectorOutput::Discarded(DiscardReason::Timeout));
                } else {
                    self.next_id += 1;
                    out.push(DetectorOutput::Command(Command {
                        id: uuid::Uuid::new_v4().to_string(),
                        text,
                        capture_start: self.capture_start,
                        capture_end: end_time,
                        follow_up: follow_up.is_some(),
                        answer,
                        context: follow_up,
                    }));
                }
                continue;
            }
            let length: usize = self
                .units
                .iter()
                .map(|u| u.text.leading.chars().count() + u.text.original.chars().count())
                .sum();
            if length > self.config.max_chars {
                out.extend(self.abort(DiscardReason::TooLong));
            }
            return out;
        }
    }

    /// The earliest end phrase and whether it asks for an answer ("answer me") rather than an action. "do it"
    /// counts only in a follow-up capture. On a tie the earlier list wins, so "do it zora" beats "do it".
    fn end_match(&self) -> (Option<(usize, usize)>, bool) {
        let mut lists = vec![(&self.config.end, false), (&self.config.answer_end, true)];
        if self.capture_follow_up.is_some() {
            lists.push((&self.config.follow_up_end, false));
        }
        let mut best: (Option<(usize, usize)>, bool) = (None, false);
        for (list, answer) in lists {
            if let Some(m) = self.first_match(list)
                && best.0.is_none_or(|(b, _)| m.0 < b)
            {
                best = (Some(m), answer);
            }
        }
        best
    }

    fn first_match(&self, phrases: &[Vec<String>]) -> Option<(usize, usize)> {
        let norms: Vec<&str> = self.units.iter().map(|u| u.text.norm.as_str()).collect();
        self.config.find(&norms, phrases)
    }
}

/// Unicode punctuation (general category P*) for the characters transcripts contain; symbols such as `$` or
/// a backtick are not punctuation, matching Foundation's `punctuationCharacters` (what the macOS speech output was tested against).
fn is_punctuation(c: char) -> bool {
    if c.is_ascii() {
        return matches!(
            c,
            '!' | '"'
                | '#'
                | '%'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | ','
                | '-'
                | '.'
                | '/'
                | ':'
                | ';'
                | '?'
                | '@'
                | '['
                | '\\'
                | ']'
                | '_'
                | '{'
                | '}'
        );
    }
    matches!(
        c,
        '…' | '“'
            | '”'
            | '‘'
            | '’'
            | '«'
            | '»'
            | '¿'
            | '¡'
            | '—'
            | '–'
            | '‐'
            | '‑'
            | '·'
            | '、'
            | '。'
            | '，'
            | '！'
            | '？'
            | '：'
            | '；'
            | '„'
            | '‚'
            | '‹'
            | '›'
    )
}

/// Trims whitespace and punctuation from both ends.
pub fn clean(s: &str) -> String {
    s.trim_matches(|c: char| c.is_whitespace() || is_punctuation(c))
        .to_string()
}
