// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Decoding audio longer than the decoder's trained input length.
//!
//! An encoder-decoder ASR model is trained on clips up to a fixed length. Past
//! it the runtimes in use here do not fail — they drift and then stop emitting,
//! so the caller receives a short transcript and no error at all.
//!
//! The limit is a property of the model, so it is declared by
//! [`crate::TranscoderDescriptor::max_decode_samples`] and honoured here, in
//! one place, for every batch decoder. A model that chunks internally —
//! whisper.cpp walks its own 30 s mel windows — declares `None` and reaches its
//! runtime through exactly the call it would have received anyway.

use crate::{
    plan_chunks_for_samples_with, ChunkSpec, CutKind, DecodeWindow, OverlapPolicy, SampleIndex,
    TimedWord, WordTiming,
};

/// A boundary the planner placed between two chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seam {
    /// First sample the chunk after the seam owns (absolute).
    pub at: SampleIndex,
    /// Silence cut or hard cut.
    pub kind: CutKind,
    /// Length of the silent run the seam sits in the middle of; zero for a
    /// hard cut. Under two seconds a breath, past it the speaker stopped —
    /// the same threshold the seam logic uses to join or keep a sentence.
    pub pause_samples: SampleIndex,
}

/// One planner block of a decode: the words a chunk owned, and the seam in
/// front of it (`None` for the first block). Post-processing operates on
/// these — aggregating whole blocks up to its own input budget, joining
/// them by the pause — never on a byte count that cuts through speech.
#[derive(Clone, Debug, PartialEq)]
pub struct Block<'a> {
    pub words: &'a [TimedWord],
    pub seam_before: Option<Seam>,
}

/// Split decoded words back into the planner's blocks using the seams the
/// decode reported. Positions are exact for measured words and, for
/// estimated ones, exact at the seams by construction: each chunk's words
/// are spread over that chunk's own window, which starts at the seam.
pub fn blocks<'a>(words: &'a [TimedWord], seams: &[Seam]) -> Vec<Block<'a>> {
    let mut out = Vec::with_capacity(seams.len() + 1);
    let mut start = 0;
    let mut seam_before = None;
    for seam in seams {
        let end = start
            + words[start..]
                .iter()
                .position(|word| word.span.start >= seam.at)
                .unwrap_or(words.len() - start);
        out.push(Block {
            words: &words[start..end],
            seam_before,
        });
        start = end;
        seam_before = Some(*seam);
    }
    out.push(Block {
        words: &words[start..],
        seam_before,
    });
    out
}

/// Overlap and silence-search budgets, as a fraction of the decoder's limit.
///
/// `plan_chunks` may cut as late as `target + search` and prepends the overlap
/// prefix of the previous cut, so a chunk can reach `target + search + overlap`
/// samples. The target is derived by subtracting both budgets from the limit,
/// which is what keeps every planned chunk inside it — see
/// `no_planned_chunk_can_exceed_the_decoder_limit`.
const SEARCH_DIVISOR: SampleIndex = 6;
const OVERLAP_DIVISOR: SampleIndex = 15;

/// The three budgets every chunk boundary is planned with, derived from one
/// decoder limit. Shared by the batch planner ([`plan_chunks_within`]) and
/// the live committed tier (`VadBatchSession`), so a live take is cut where
/// the same audio would be cut as a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkBudgets {
    /// Nominal chunk length: the cut is searched around `start + target`.
    pub target: SampleIndex,
    /// How far on either side of the nominal boundary silence is searched.
    pub search: SampleIndex,
    /// Prefix of the previous chunk repeated into the next after a hard cut.
    pub overlap: SampleIndex,
}

impl ChunkBudgets {
    /// Audio a chunk must have available, from its start, before a boundary
    /// can be planted: the batch planner only cuts while more than this
    /// remains, and a live session can decide at exactly the same point
    /// because the search window never looks past it.
    pub fn plant_after(self) -> SampleIndex {
        self.target.saturating_add(self.search)
    }
}

/// Whether `max_decode_samples` leaves the planner a nominal length of at
/// least one second to search around. Below that `plan_chunks_within` slices
/// hard on the limit itself — fine for a file, not a live configuration, so
/// `VadBatchSession` refuses it.
pub fn limit_is_plannable(max_decode_samples: SampleIndex) -> bool {
    let rate = SampleIndex::from(crate::SAMPLE_RATE_HZ);
    let search = (max_decode_samples / SEARCH_DIVISOR).max(1);
    let overlap = (max_decode_samples / OVERLAP_DIVISOR).max(1);
    max_decode_samples.saturating_sub(search + overlap) >= rate
}

/// Budgets as `plan_chunks` actually applies them: `target` and `search` in
/// WHOLE seconds (the planner's unit — a 5 s limit searches 0 s around a
/// 3 s nominal), `overlap` in samples. One source for the file decode and
/// the live tier: a sample-precise reading here would let the live tier plant
/// two boundaries where the file decode plants three.
pub fn chunk_budgets(max_decode_samples: SampleIndex) -> ChunkBudgets {
    let rate = SampleIndex::from(crate::SAMPLE_RATE_HZ);
    let search = (max_decode_samples / SEARCH_DIVISOR).max(1);
    let overlap = (max_decode_samples / OVERLAP_DIVISOR).max(1);
    let target = max_decode_samples.saturating_sub(search + overlap);
    ChunkBudgets {
        target: (target / rate).max(1) * rate,
        search: (search / rate) * rate,
        overlap,
    }
}

/// Plan chunks that each fit inside `max_decode_samples`.
///
/// Boundaries land in the quietest stretch near each target; where speech is
/// continuous the planner cuts hard and repeats a prefix into the next chunk so
/// no word is decoded by only one side of a boundary.
pub fn plan_chunks_within(
    audio: &[f32],
    sample_rate: u32,
    max_decode_samples: SampleIndex,
) -> Vec<ChunkSpec> {
    let rate = SampleIndex::from(sample_rate.max(1));
    let search = (max_decode_samples / SEARCH_DIVISOR).max(1);
    let overlap = (max_decode_samples / OVERLAP_DIVISOR).max(1);
    let target = max_decode_samples.saturating_sub(search + overlap);

    // A limit too small to hold its own budgets leaves no room to search for
    // silence, so cut hard on the limit itself. `plan_chunks` works in whole
    // seconds, and a sub-second limit cannot be expressed to it at all — the
    // floor would round up to one second and hand the decoder twice what it
    // accepts, so those are sliced here instead.
    if target < rate {
        let limit = max_decode_samples.max(1) as usize;
        return (0..audio.len())
            .step_by(limit)
            .map(|start| ChunkSpec {
                start_sample: start,
                end_sample: (start + limit).min(audio.len()),
                overlap_prefix_samples: 0,
                cut_before: if start == 0 {
                    CutKind::Start
                } else {
                    CutKind::Hard
                },
                pause_samples: 0,
            })
            .collect();
    }

    plan_chunks_for_samples_with(
        audio,
        sample_rate,
        (target / rate).max(1),
        search / rate,
        overlap as f64 / rate as f64,
        OverlapPolicy::EveryCut,
    )
}

/// What a chunked decode did, so a seam artefact can be told apart from a
/// decoder error afterwards.
///
/// Without this, a strange word near a boundary is unattributable: one has to
/// guess where the seams fell from word positions. Reported by
/// [`decode_long_form_reporting`] and logged by the caller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LongFormStats {
    /// Number of decoder calls. 1 means the audio was never split.
    pub chunks: usize,
    /// Each boundary between chunks, in decode order: where it fell, how the
    /// planner chose it, and the pause it sits in. The text owned after a
    /// seam starts with the first word whose span begins at or past `at`,
    /// so a consumer can rebuild the planner's blocks from the words
    /// ([`blocks`]) — the unit a post-processor should aggregate and never
    /// split, and the only place it can tell a breath from a paragraph.
    pub seams: Vec<Seam>,
    /// Chunks the decoder refused outright, as `(start, end)` sample spans.
    ///
    /// A decoder can fail on ONE chunk — Cohere stops with "decode hit the
    /// context/generation cap" when thirty seconds hold more speech than its
    /// generation budget. That must cost those thirty seconds, never the whole
    /// recording, so the failure is recorded and the remaining chunks stand.
    pub failed_spans: Vec<(SampleIndex, SampleIndex)>,
    /// Chunks that only succeeded after being split further.
    pub retried_chunks: usize,
    /// Words a chunk decoded but was not allowed to own.
    ///
    /// Mostly words inside a repeated head, which belong to the previous
    /// chunk — but also any word a decoder placed past its chunk's end. Both
    /// are dropped, and a speaker who repeats himself can lose real speech
    /// this way, so a rising count is worth watching rather than assumed
    /// correct.
    pub words_dropped_at_boundaries: usize,
    /// Seams where the repeated head was found by TEXT — the words the
    /// decoder wrote for the overlap matched the previous chunk's tail —
    /// rather than by estimated positions. See [`own_words_after_seam`].
    pub seams_reconciled_by_text: usize,
    /// Silence cuts where a probe decode straddling the cut was run.
    pub seam_probes: usize,
    /// Silence cuts the probe read as a breath, not a full stop: the
    /// previous chunk's fragment stop was undone.
    pub seams_joined: usize,
}

/// Decode `audio` for `window`, splitting it when the decoder cannot take it
/// whole.
///
/// `decode` is invoked once per chunk with that chunk's own absolute
/// [`DecodeWindow`], so a runtime that returns absolute word positions needs no
/// special handling. Words landing in a chunk's repeated head belong to the
/// previous chunk and are dropped there, which is what stops a boundary word
/// being emitted twice.
///
/// When `max_decode_samples` is `None`, or the audio already fits, `decode` is
/// called exactly once with the window it was given — byte for byte the
/// behaviour of a runtime that needs no chunking.
pub fn decode_long_form<E>(
    audio: &[f32],
    window: DecodeWindow,
    sample_rate: u32,
    max_decode_samples: Option<SampleIndex>,
    decode: impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, E>,
) -> Result<Vec<TimedWord>, E> {
    decode_long_form_reporting(audio, window, sample_rate, max_decode_samples, decode)
        .map(|(words, _)| words)
}

/// [`decode_long_form`], plus a description of where it cut and what it
/// dropped.
pub fn decode_long_form_reporting<E>(
    audio: &[f32],
    window: DecodeWindow,
    sample_rate: u32,
    max_decode_samples: Option<SampleIndex>,
    mut decode: impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, E>,
) -> Result<(Vec<TimedWord>, LongFormStats), E> {
    let limit = match max_decode_samples {
        Some(limit) if limit > 0 && audio.len() as SampleIndex > limit => limit,
        _ => {
            let mut words = decode(audio, window)?;
            // A text-only decoder spreads its words over the whole window,
            // context included; the caller's window says what it asked for.
            words.retain(|word| window.word_is_eligible(word));
            return Ok((
                words,
                LongFormStats {
                    chunks: 1,
                    ..LongFormStats::default()
                },
            ));
        }
    };

    let base = window.audio.start;
    let mut words: Vec<TimedWord> = Vec::new();
    let mut stats = LongFormStats::default();
    // From here on a decoder error is data, not a failure: it costs its own
    // chunk and nothing else.
    let plan = plan_chunks_within(audio, sample_rate, limit);
    for chunk in plan.iter() {
        let slice = &audio[chunk.start_sample..chunk.end_sample];
        let chunk_window = chunk_window(chunk, base);
        stats.chunks += 1;
        if stats.chunks > 1 {
            stats.seams.push(Seam {
                at: chunk_window.eligible.start,
                kind: chunk.cut_before,
                pause_samples: chunk.pause_samples as SampleIndex,
            });
        }
        let owned = decode_planned_chunk(
            &words,
            slice,
            chunk_window,
            chunk.cut_before,
            chunk.pause_samples as SampleIndex,
            &mut stats,
            &mut decode,
        );
        if owned.continues_previous_sentence {
            if let Some(last) = words.last_mut() {
                join_previous_sentence(last);
            }
        }
        words.extend(owned.words);
    }

    // The caller's own window still decides what it asked for: a preview window
    // wants only its eligible zone, while the authoritative Stop window covers
    // everything. Chunking must not widen the answer.
    words.retain(|word| window.word_is_eligible(word));
    Ok((words, stats))
}

/// The decode window of one planned chunk, in absolute samples: the overlap
/// prefix is heard as context only, the rest is what the chunk owns.
pub fn chunk_window(chunk: &ChunkSpec, base: SampleIndex) -> DecodeWindow {
    let start = base + chunk.start_sample as SampleIndex;
    let end = base + chunk.end_sample as SampleIndex;
    let eligible_start = start + chunk.overlap_prefix_samples as SampleIndex;
    DecodeWindow {
        audio: crate::SampleSpan::new(start, end),
        context: crate::SampleSpan::new(start, eligible_start),
        eligible: crate::SampleSpan::new(eligible_start, end),
        unstable_tail: crate::SampleSpan::new(end, end),
    }
}

/// What one planned chunk contributes: the words it owns, and whether the
/// previous chunk's sentence goes on into it.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnedWords {
    pub words: Vec<TimedWord>,
    /// A decoder that heard both sides of the cut wrote the first owned
    /// word in lowercase: the sentence goes on. The caller then undoes the
    /// full stop the previous chunk's decoder put at the end of ITS audio
    /// ([`join_previous_sentence`]); the first owned word is already
    /// lowercased here.
    pub continues_previous_sentence: bool,
}

/// How much audio the seam probe hears before the cut: the planner's
/// overlap, two seconds, five or six words — enough for the decoder to know
/// how the previous chunk ended.
const SEAM_PROBE_BEFORE_SAMPLES: SampleIndex = 2 * crate::SAMPLE_RATE_HZ as SampleIndex;

/// And after it: four seconds, so the probe writes at least two of the
/// chunk's first words and the match is trusted. Shorter probes were found to
/// hear too little to match the chunk's first words.
const SEAM_PROBE_AFTER_SAMPLES: SampleIndex = 4 * crate::SAMPLE_RATE_HZ as SampleIndex;

/// Longest pause a seam is still allowed to join across. Joins that were
/// judged correct in measurement sat in pauses up to about 1.9 s; a longer
/// pause leaves the probe hearing mostly silence, which decoders fill with
/// memorised training phrases. Past two seconds the speaker has stopped; the
/// decoder's reading of the next words does not outrank that.
const SEAM_JOINABLE_PAUSE_SAMPLES: SampleIndex = 2 * crate::SAMPLE_RATE_HZ as SampleIndex;

/// Decode ONE planned chunk exactly as the batch loop does: resiliently
/// (halved on refusal), keeping only the words the chunk owns, and deciding
/// whether the previous sentence goes on. The live committed tier
/// (`VadBatchSession`) calls this for every chunk it commits, so a live take
/// and a file decode of the same audio go through the same function, not
/// two implementations of the same idea.
///
/// The chunk's own decode starts FRESH after a silence cut — at the pause,
/// without the overlap — because a decoder started mid-sentence sometimes
/// stays lowercase and unpunctuated for the whole chunk. After a hard cut it hears the
/// overlap, since the cut went through a word. The seam verdict comes from
/// a separate, short probe decode straddling the cut
/// ([`SEAM_PROBE_BEFORE_SAMPLES`] + [`SEAM_PROBE_AFTER_SAMPLES`]): the one decoder that heard both
/// sides says whether the sentence continues, and the chunk's text is only
/// touched on its first word.
///
/// `previous` is every word already owned before this chunk (the text so
/// far); `audio` is the planned slice, overlap prefix included;
/// `cut_before` is how the boundary in front of it was chosen and
/// `pause_samples` how long the pause it sits in is (zero for a hard cut).
pub fn decode_planned_chunk<E>(
    previous: &[TimedWord],
    audio: &[f32],
    window: DecodeWindow,
    cut_before: CutKind,
    pause_samples: SampleIndex,
    stats: &mut LongFormStats,
    decode: &mut impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, E>,
) -> OwnedWords {
    let overlap = window.context.len() as usize;
    let (own_audio, own_window) = if cut_before == CutKind::Silence {
        (&audio[overlap.min(audio.len())..], window.without_context())
    } else {
        (audio, window)
    };
    let decoded = decode_chunk_resiliently(own_audio, own_window, stats, decode);
    let mut words = own_words_after_seam(previous, decoded, own_window, cut_before, stats);

    let continues_previous_sentence = match cut_before {
        CutKind::Start => false,
        // The chunk's own decoder heard the overlap: its first owned word
        // carries the verdict.
        CutKind::Hard => {
            previous.last().is_some_and(ends_with_a_fragment_stop)
                && words.first().is_some_and(starts_in_lowercase)
        }
        CutKind::Silence => {
            let verdict = pause_samples < SEAM_JOINABLE_PAUSE_SAMPLES
                && previous.last().is_some_and(ends_with_a_fragment_stop)
                && seam_probe_says_the_sentence_goes_on(
                    audio, window, overlap, &words, stats, decode,
                );
            if verdict {
                if let Some(first) = words.first_mut() {
                    lowercase_initial(first);
                }
            }
            verdict
        }
    };
    OwnedWords {
        words,
        continues_previous_sentence,
    }
}

/// Decode the audio straddling the cut and read, off the way that decoder
/// wrote the chunk's first owned words, whether they continue the previous
/// sentence. Conservative on every doubt: no probe text, the chunk's first
/// words not found in it, or found at its very start (the probe heard no
/// context) all mean "leave the punctuation alone".
fn seam_probe_says_the_sentence_goes_on<E>(
    audio: &[f32],
    window: DecodeWindow,
    overlap: usize,
    owned: &[TimedWord],
    stats: &mut LongFormStats,
    decode: &mut impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, E>,
) -> bool {
    let Some(first_owned) = owned.first() else {
        return false;
    };
    let before = overlap.min(SEAM_PROBE_BEFORE_SAMPLES as usize);
    let after = (audio.len() - overlap).min(SEAM_PROBE_AFTER_SAMPLES as usize);
    if before == 0 || after == 0 {
        return false;
    }
    let cut = window.audio.start + overlap as SampleIndex;
    let probe_window = DecodeWindow {
        audio: crate::SampleSpan::new(cut - before as SampleIndex, cut + after as SampleIndex),
        context: crate::SampleSpan::new(cut - before as SampleIndex, cut - before as SampleIndex),
        eligible: crate::SampleSpan::new(cut - before as SampleIndex, cut + after as SampleIndex),
        unstable_tail: crate::SampleSpan::new(
            cut + after as SampleIndex,
            cut + after as SampleIndex,
        ),
    };
    stats.seam_probes += 1;
    let Ok(probe) = decode(&audio[overlap - before..overlap + after], probe_window) else {
        return false;
    };
    let probe: Vec<&TimedWord> = probe
        .iter()
        .filter(|word| !word.normalized().is_empty())
        .collect();
    let head: Vec<String> = owned
        .iter()
        .map(TimedWord::normalized)
        .filter(|word| !word.is_empty())
        .take(SEAM_CANDIDATE_WORDS)
        .collect();
    if probe.len() < 2 || head.is_empty() {
        return false;
    }

    // Where in the probe do the chunk's first words start?
    let mut best: Option<(usize, usize)> = None; // (run, probe index)
    for start in 1..probe.len() {
        let mut run = 0;
        while start + run < probe.len()
            && run < head.len()
            && probe[start + run].normalized() == head[run]
        {
            run += 1;
        }
        if run > 0 && best.map_or(true, |(best_run, _)| run > best_run) {
            best = Some((run, start));
        }
    }
    let Some((run, at)) = best else {
        return false;
    };
    let trusted = run >= 2 || head[0].chars().count() >= SEAM_LONE_WORD_MIN_CHARS;
    if !trusted {
        return false;
    }
    let _ = first_owned;
    let joined = starts_in_lowercase(probe[at])
        && !ends_with_a_fragment_stop(probe[at - 1])
        && !probe[at - 1].text.ends_with(['?', '!']);
    if joined {
        stats.seams_joined += 1;
    }
    joined
}

fn lowercase_initial(word: &mut TimedWord) {
    let mut characters = word.text.chars();
    if let Some(initial) = characters.next() {
        if initial.is_uppercase() {
            let rest: String = characters.collect();
            // An acronym or a CamelCase name keeps its capital.
            if !rest.chars().any(char::is_uppercase) && !rest.is_empty() {
                word.text = initial.to_lowercase().chain(rest.chars()).collect();
            }
        }
    }
}

/// Most words a hard-cut overlap holds on either side. Two seconds of speech
/// is five or six words; eight leaves room for a fast speaker and a partial
/// word at each edge without letting a genuinely repeated phrase further back
/// pass for the overlap.
const SEAM_CANDIDATE_WORDS: usize = 8;

/// A one-word match is only trusted when the word is long enough not to be a
/// function word that could recur by chance ("de", "la", "the", "and") — or
/// when it sits exactly where the overlap puts it, last of the tail and first
/// of the head.
const SEAM_LONE_WORD_MIN_CHARS: usize = 4;

/// Decide which of a chunk's decoded words the chunk owns.
///
/// The first chunk (empty `window.context`) owns every word in its eligible
/// zone. Every later chunk also heard the overlap prefix and wrote words for
/// it — words that belong to the previous chunk. With measured positions
/// those words are exactly the ones inside the context span. With ESTIMATED
/// positions (a text-only decoder, words spread evenly over the window) the
/// span is not trustworthy: a chunk holding two seconds of overlap speech and
/// twenty of silence spreads its three words over twenty-two seconds, every
/// one lands past the context, and the previous chunk's last words come out
/// twice. So for estimated words the head is found by TEXT: the longest run
/// of words at the start of this chunk that repeats the tail of the previous
/// one, allowing one garbage token first (a partial word at the overlap's
/// edge). When the text gives no match, a silence cut means the overlap was
/// the pause itself and the decoder wrote nothing for it — every word is the
/// chunk's — while a hard cut falls back on the positions.
pub fn own_words_after_seam(
    previous: &[TimedWord],
    decoded: Vec<TimedWord>,
    window: DecodeWindow,
    cut_before: CutKind,
    stats: &mut LongFormStats,
) -> Vec<TimedWord> {
    let offered = decoded.len();
    let estimated = decoded
        .iter()
        .any(|word| word.timing == WordTiming::Estimated);
    let by_position = |decoded: Vec<TimedWord>| -> Vec<TimedWord> {
        decoded
            .into_iter()
            .filter(|word| window.word_is_eligible(word))
            .collect()
    };
    let kept = if window.context.is_empty() || !estimated {
        by_position(decoded)
    } else {
        match repeated_head_len(previous, &decoded) {
            Some(head) => {
                stats.seams_reconciled_by_text += 1;
                decoded.into_iter().skip(head).collect::<Vec<_>>()
            }
            None if cut_before == CutKind::Silence => decoded,
            None => by_position(decoded),
        }
    };
    stats.words_dropped_at_boundaries += offered - kept.len();
    kept
}

/// Number of words at the head of `decoded` that repeat the tail of
/// `previous`: the end (exclusive) of the longest common run of normalized
/// words between the last [`SEAM_CANDIDATE_WORDS`] of `previous` and the
/// first of `decoded`, the run starting at the first or second word of
/// `decoded`. Punctuation-only tokens ("?", "—") are transparent: they
/// neither break a run nor count as words, and those trailing a matched
/// run go with it.
fn repeated_head_len(previous: &[TimedWord], decoded: &[TimedWord]) -> Option<usize> {
    let tail_start = previous.len().saturating_sub(SEAM_CANDIDATE_WORDS);
    let tail: Vec<String> = previous[tail_start..]
        .iter()
        .map(TimedWord::normalized)
        .filter(|word| !word.is_empty())
        .collect();
    // (index in `decoded`, normalized text) of the head's real words.
    let head: Vec<(usize, String)> = decoded
        .iter()
        .enumerate()
        .map(|(index, word)| (index, word.normalized()))
        .filter(|(_, word)| !word.is_empty())
        .take(SEAM_CANDIDATE_WORDS)
        .collect();
    if tail.is_empty() || head.is_empty() {
        return None;
    }

    // (run length, index in `head` of the run's last word, run at the seam)
    let mut best: Option<(usize, usize, bool)> = None;
    for head_start in 0..head.len().min(2) {
        for tail_start in 0..tail.len() {
            let mut run = 0;
            while head_start + run < head.len()
                && tail_start + run < tail.len()
                && head[head_start + run].1 == tail[tail_start + run]
            {
                run += 1;
            }
            let at_seam = head_start == 0 && tail_start + run == tail.len();
            if run > 0 && best.map_or(true, |(best_run, _, _)| run > best_run) {
                best = Some((run, head_start + run - 1, at_seam));
            }
        }
    }

    let (run, last, at_seam) = best?;
    let trusted = run >= 2 || at_seam || head[last].1.chars().count() >= SEAM_LONE_WORD_MIN_CHARS;
    if !trusted {
        return None;
    }
    let mut end = head[last].0 + 1;
    while decoded
        .get(end)
        .is_some_and(|word| word.normalized().is_empty())
    {
        end += 1;
    }
    Some(end)
}

/// The full stop a decoder puts after the last word of whatever audio it was
/// handed. A question or an exclamation mark is a claim about intonation,
/// not about the audio ending, and an ellipsis is the decoder's own way of
/// writing a trailing hesitation; only the plain stop is a fragment stop.
fn ends_with_a_fragment_stop(word: &TimedWord) -> bool {
    word.text.ends_with('.') && !word.text.ends_with("...")
}

fn starts_in_lowercase(word: &TimedWord) -> bool {
    word.text.chars().next().is_some_and(char::is_lowercase)
}

/// The next chunk's decoder, having heard how this one ended, went on with
/// the sentence: undo the full stop this chunk's decoder put at the end of
/// its audio. Applied by the caller to the last word it owns before the
/// chunk that reported [`OwnedWords::continues_previous_sentence`].
pub fn join_previous_sentence(last_of_previous: &mut TimedWord) {
    if !ends_with_a_fragment_stop(last_of_previous) {
        return;
    }
    if let Some(stripped) = last_of_previous.text.strip_suffix('.') {
        if !stripped.is_empty() {
            last_of_previous.text = stripped.to_owned();
        }
    }
}

/// Smallest span worth splitting again. Below this a failure is the decoder's
/// answer, not a budget problem, and halving further only multiplies seams.
const MIN_RETRY_SAMPLES: SampleIndex = 4 * crate::SAMPLE_RATE_HZ as SampleIndex;

/// Decode one chunk, halving it when the decoder refuses.
///
/// A refusal here is usually "too much speech for one generation budget", and
/// the same audio in two halves fits. When even a half fails, that span is
/// recorded as lost and the rest of the recording still comes back — losing
/// thirty seconds is bad, losing everything after them is unacceptable.
fn decode_chunk_resiliently<E>(
    audio: &[f32],
    window: DecodeWindow,
    stats: &mut LongFormStats,
    decode: &mut impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, E>,
) -> Vec<TimedWord> {
    if let Ok(words) = decode(audio, window) {
        return words;
    }
    if window.audio.len() < MIN_RETRY_SAMPLES || audio.len() < 2 {
        stats
            .failed_spans
            .push((window.audio.start, window.audio.end));
        return Vec::new();
    }

    stats.retried_chunks += 1;
    let middle = audio.len() / 2;
    let split = window.audio.start + middle as SampleIndex;
    let left = DecodeWindow {
        audio: crate::SampleSpan::new(window.audio.start, split),
        context: window.context,
        eligible: crate::SampleSpan::new(window.eligible.start.min(split), split),
        unstable_tail: crate::SampleSpan::new(split, split),
    };
    let right = DecodeWindow {
        audio: crate::SampleSpan::new(split, window.audio.end),
        context: crate::SampleSpan::new(split, split),
        eligible: crate::SampleSpan::new(split, window.eligible.end.max(split)),
        unstable_tail: window.unstable_tail,
    };
    let mut words = decode_chunk_resiliently(&audio[..middle], left, stats, decode);
    words.extend(decode_chunk_resiliently(
        &audio[middle..],
        right,
        stats,
        decode,
    ));
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{words_to_text, SampleSpan, SAMPLE_RATE_HZ};

    fn whole_window(len: usize) -> DecodeWindow {
        let end = len as SampleIndex;
        DecodeWindow {
            audio: SampleSpan::new(0, end),
            context: SampleSpan::new(0, 0),
            eligible: SampleSpan::new(0, end),
            unstable_tail: SampleSpan::new(end, end),
        }
    }

    // ----- seams: which words a chunk owns, and how the sentences join -----

    const RATE: SampleIndex = SAMPLE_RATE_HZ as SampleIndex;

    /// 40 s of continuous "speech" the planner must cut hard at 23 s: the
    /// second chunk re-hears a 2 s overlap in the middle of a word.
    fn hard_cut_fixture() -> (Vec<f32>, SampleIndex, Vec<ChunkSpec>) {
        let limit = 30 * RATE;
        let audio = vec![0.3_f32; RATE as usize * 40];
        let plan = plan_chunks_within(&audio, SAMPLE_RATE_HZ, limit);
        assert_eq!(plan.len(), 2, "40 s of continuous speech is two chunks");
        assert_eq!(plan[1].cut_before, CutKind::Hard);
        (audio, limit, plan)
    }

    /// The same, with a one-second pause at 22 s: the planner cuts in it, and
    /// the second chunk still carries the two seconds before the cut for the
    /// seam probe.
    fn silence_cut_fixture() -> (Vec<f32>, SampleIndex, Vec<ChunkSpec>) {
        let limit = 30 * RATE;
        let mut audio = vec![0.3_f32; RATE as usize * 40];
        for sample in audio
            .iter_mut()
            .skip(RATE as usize * 22)
            .take(RATE as usize)
        {
            *sample = 0.0;
        }
        let plan = plan_chunks_within(&audio, SAMPLE_RATE_HZ, limit);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[1].cut_before, CutKind::Silence, "the pause is the cut");
        assert_eq!(plan[1].overlap_prefix_samples as SampleIndex, 2 * RATE);
        (audio, limit, plan)
    }

    /// A text-only decoder answering a fixed text per call: `[first chunk,
    /// second chunk, seam probe]`, told apart by what it is handed — the
    /// probe is the only call shorter than ten seconds. Every answer is
    /// spread over the window as the transcoders do.
    fn scripted_untimed(
        plan: &[ChunkSpec],
        texts: [&'static str; 3],
    ) -> impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, ()> {
        let second_start = (plan[1].start_sample + plan[1].overlap_prefix_samples) as SampleIndex;
        let second_slice_start = plan[1].start_sample as SampleIndex;
        move |_audio, window| {
            let text = if window.audio.len() < 10 * RATE {
                texts[2]
            } else if window.audio.start == second_start || window.audio.start == second_slice_start
            {
                texts[1]
            } else {
                texts[0]
            };
            Ok(crate::spread_untimed_words(text, window))
        }
    }

    fn decode_all(
        audio: &[f32],
        limit: SampleIndex,
        decode: impl FnMut(&[f32], DecodeWindow) -> Result<Vec<TimedWord>, ()>,
    ) -> (String, LongFormStats) {
        let (words, stats) = decode_long_form_reporting(
            audio,
            whole_window(audio.len()),
            SAMPLE_RATE_HZ,
            Some(limit),
            decode,
        )
        .unwrap();
        (words_to_text(&words), stats)
    }

    /// After a hard cut the overlap words came back with positions that put
    /// them past the context (the chunk is mostly silence, so its few words
    /// are spread thin): the text rule sees they repeat the previous tail
    /// and drops them, where the time rule would have kept them twice.
    #[test]
    fn a_re_heard_tail_is_dropped_by_text_when_positions_are_estimated() {
        let (audio, limit, plan) = hard_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "tu le passeras à l'agent pour évaluer la qualité.",
                "la qualité.",
                "",
            ],
        );

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(text, "tu le passeras à l'agent pour évaluer la qualité.");
        assert_eq!(stats.seams_reconciled_by_text, 1);
        assert_eq!(stats.words_dropped_at_boundaries, 2);
    }

    /// After a silence cut the chunk's own decode starts fresh, at the pause:
    /// the decoder is never handed the overlap, so nothing is re-heard and
    /// nothing is dropped.
    #[test]
    fn a_silence_cut_chunk_is_decoded_fresh_from_the_pause() {
        let (audio, limit, plan) = silence_cut_fixture();
        let mut calls: Vec<DecodeWindow> = Vec::new();
        let cut = (plan[1].start_sample + plan[1].overlap_prefix_samples) as SampleIndex;
        let decode = |_audio: &[f32], window: DecodeWindow| -> Result<Vec<TimedWord>, ()> {
            calls.push(window);
            Ok(crate::spread_untimed_words("some words here.", window))
        };

        let (_, stats) = decode_all(&audio, limit, decode);

        let second = calls
            .iter()
            .find(|window| window.audio.len() >= 10 * RATE && window.audio.start != 0)
            .expect("the second chunk was decoded");
        assert_eq!(second.audio.start, cut, "the chunk starts at the pause");
        assert!(second.context.is_empty());
        assert_eq!(stats.words_dropped_at_boundaries, 0);
        assert_eq!(stats.seam_probes, 1, "one probe straddling the cut");
    }

    /// A breath, not a full stop: the probe heard "apart from", the pause,
    /// then "like movies", and wrote the continuation in lowercase. The
    /// first chunk's fragment stop goes and the chunk's capital with it.
    #[test]
    fn a_silence_cut_the_probe_reads_as_a_breath_joins_the_sentence() {
        let (audio, limit, plan) = silence_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "I studied in a field apart from.",
                "Like movies, you know, but now I think.",
                "apart from like movies, you know",
            ],
        );

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(
            text,
            "I studied in a field apart from like movies, you know, but now I think."
        );
        assert_eq!(stats.seams_joined, 1);
    }

    /// A pause of more than two seconds is a stop whatever the probe says:
    /// no probe is even run.
    #[test]
    fn a_long_pause_is_never_joined() {
        let limit = 30 * RATE;
        let mut audio = vec![0.3_f32; RATE as usize * 40];
        for sample in audio
            .iter_mut()
            .skip(RATE as usize * 21)
            .take(RATE as usize * 3)
        {
            *sample = 0.0;
        }
        let plan = plan_chunks_within(&audio, SAMPLE_RATE_HZ, limit);
        assert_eq!(plan[1].cut_before, CutKind::Silence);
        assert!(plan[1].pause_samples as SampleIndex >= 3 * RATE - RATE / 10);
        let decode = scripted_untimed(
            &plan,
            [
                "I studied in a field apart from.",
                "Like movies, you know.",
                "apart from like movies, you know",
            ],
        );

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(
            text,
            "I studied in a field apart from. Like movies, you know."
        );
        assert_eq!(stats.seam_probes, 0);
    }

    /// A real sentence end: the probe capitalized the chunk's first word, so
    /// the first chunk keeps its stop and the chunk its capital.
    #[test]
    fn a_silence_cut_the_probe_reads_as_a_full_stop_keeps_the_punctuation() {
        let (audio, limit, plan) = silence_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "Quels quatre autres cas.",
                "Je ne suis pas sûr de comprendre.",
                "autres cas. Je ne suis",
            ],
        );

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(
            text,
            "Quels quatre autres cas. Je ne suis pas sûr de comprendre."
        );
        assert_eq!(stats.seams_joined, 0);
    }

    /// Every doubt leaves the punctuation alone: a probe that heard only the
    /// pause, one that disagrees with the chunk on its first words, and one
    /// that put the chunk's words at its very start (no context heard).
    #[test]
    fn a_doubtful_probe_changes_nothing() {
        for probe in [
            "",
            "apart from lack movies",
            "like movies, you know",
            "from? like movies",
        ] {
            let (audio, limit, plan) = silence_cut_fixture();
            let decode = scripted_untimed(
                &plan,
                [
                    "I studied in a field apart from.",
                    "Like movies, you know.",
                    probe,
                ],
            );
            let (text, stats) = decode_all(&audio, limit, decode);
            assert_eq!(
                text, "I studied in a field apart from. Like movies, you know.",
                "probe {probe:?}"
            );
            assert_eq!(stats.seams_joined, 0);
        }
    }

    /// Across a hard cut the chunk's own decoder heard "passé comme un" and
    /// went on in lowercase: the stop goes, the continuation stays as
    /// written, no probe needed.
    #[test]
    fn a_hard_cut_joins_the_sentence_from_the_chunk_s_own_decode() {
        let (audio, limit, plan) = hard_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "ça doit simplement être passé comme un.",
                "comme un une variable au système de workflow.",
                "",
            ],
        );

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(
            text,
            "ça doit simplement être passé comme un une variable au système de workflow."
        );
        assert_eq!(stats.seams_reconciled_by_text, 1);
        assert_eq!(stats.seam_probes, 0);
    }

    /// One garbage token at the overlap's edge (a word the cut sliced in
    /// half) does not hide the match.
    #[test]
    fn a_partial_word_at_the_overlap_edge_is_skipped() {
        let (audio, limit, plan) = hard_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "je vais essayer de faire au moins un tout petit peu plus.",
                "tit peu plus que trente secondes.",
                "",
            ],
        );

        let (text, _) = decode_all(&audio, limit, decode);

        assert_eq!(
            text,
            "je vais essayer de faire au moins un tout petit peu plus que trente secondes."
        );
    }

    /// A lone short word is a match only where the overlap puts it: last of
    /// the tail, first of the head.
    #[test]
    fn a_lone_short_word_counts_only_exactly_at_the_seam() {
        let (audio, limit, plan) = hard_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "il faudrait du coup les rajouter dans la.",
                "la liste des recettes.",
                "",
            ],
        );
        let (text, stats) = decode_all(&audio, limit, decode);
        assert_eq!(
            text,
            "il faudrait du coup les rajouter dans la liste des recettes."
        );
        assert_eq!(stats.seams_reconciled_by_text, 1);

        // The same word elsewhere in the tail is not the overlap.
        let (audio, limit, plan) = hard_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "il faudrait du coup la rajouter dans le.",
                "la liste des recettes.",
                "",
            ],
        );
        let (_, stats) = decode_all(&audio, limit, decode);
        assert_eq!(stats.seams_reconciled_by_text, 0);
    }

    /// No text match after a hard cut: the decoder garbled the overlap, and
    /// the estimated positions are all that is left — the head inside the
    /// context goes, as before.
    #[test]
    fn a_hard_cut_without_a_text_match_falls_back_on_positions() {
        let (audio, limit, plan) = hard_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "il faudrait du coup les rajouter dans la.",
                "xq liste des recettes.",
                "",
            ],
        );

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(stats.seams_reconciled_by_text, 0);
        // "xq" was estimated inside the 2 s context of a 19 s chunk.
        assert_eq!(
            text,
            "il faudrait du coup les rajouter dans la liste des recettes."
        );
    }

    /// Measured positions are trusted over text: a decoder with real
    /// timestamps that places a repeated phrase AFTER the context keeps it —
    /// the speaker really said it twice.
    #[test]
    fn measured_positions_keep_a_genuine_repetition() {
        let (audio, limit, plan) = hard_cut_fixture();
        let first = chunk_window(&plan[0], 0);
        let second = chunk_window(&plan[1], 0);
        let decode = move |_audio: &[f32], window: DecodeWindow| -> Result<Vec<TimedWord>, ()> {
            if window.audio.start == first.audio.start {
                Ok(vec![
                    TimedWord::new("of", 0, RATE),
                    TimedWord::new("course,", RATE, 2 * RATE),
                ])
            } else {
                let start = second.eligible.start;
                Ok(vec![
                    // In the context: the previous chunk's words, re-heard.
                    TimedWord::new("of", second.audio.start, second.audio.start + RATE),
                    TimedWord::new("course,", second.audio.start + RATE, start),
                    // Past it: said again, for real.
                    TimedWord::new("of", start, start + RATE),
                    TimedWord::new("course.", start + RATE, start + 2 * RATE),
                ])
            }
        };

        let (text, stats) = decode_all(&audio, limit, decode);

        assert_eq!(text, "of course, of course.");
        assert_eq!(stats.seams_reconciled_by_text, 0);
        assert_eq!(stats.words_dropped_at_boundaries, 2);
    }

    fn word(text: &str) -> TimedWord {
        TimedWord::new(text, 0, 1)
    }

    #[test]
    fn only_a_plain_stop_is_a_fragment_stop() {
        for (last, expected) in [
            ("qualité.", "qualité"),
            ("vraiment?", "vraiment?"),
            ("non!", "non!"),
            ("enfin...", "enfin..."),
            (".", "."),
        ] {
            let mut last_word = word(last);
            join_previous_sentence(&mut last_word);
            assert_eq!(last_word.text, expected, "{last}");
        }
    }

    #[test]
    fn a_joined_first_word_keeps_an_acronym_s_capitals() {
        for (first, expected) in [
            ("Like", "like"),
            ("NVIDIA", "NVIDIA"),
            ("SuperWhisper", "SuperWhisper"),
            ("I", "I"),
        ] {
            let mut w = word(first);
            lowercase_initial(&mut w);
            assert_eq!(w.text, expected, "{first}");
        }
    }

    /// The planner's blocks come back out of the words: one per chunk, the
    /// seam in front of each carrying the pause the post-processor needs.
    #[test]
    fn the_decode_s_words_split_back_into_the_planner_s_blocks() {
        let (audio, limit, plan) = silence_cut_fixture();
        let decode = scripted_untimed(
            &plan,
            [
                "I studied in a field apart from.",
                "Like movies, you know.",
                "apart from like movies",
            ],
        );
        let (words, stats) = decode_long_form_reporting(
            &audio,
            whole_window(audio.len()),
            SAMPLE_RATE_HZ,
            Some(limit),
            decode,
        )
        .unwrap();

        let blocks = blocks(&words, &stats.seams);

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].seam_before, None);
        assert_eq!(
            words_to_text(blocks[0].words),
            "I studied in a field apart from"
        );
        let seam = blocks[1]
            .seam_before
            .expect("a seam before the second block");
        assert_eq!(seam.kind, CutKind::Silence);
        assert!(
            seam.pause_samples >= RATE - RATE / 10,
            "the one-second pause"
        );
        assert_eq!(
            seam.at,
            plan[1].start_sample as SampleIndex + plan[1].overlap_prefix_samples as SampleIndex
        );
        assert_eq!(words_to_text(blocks[1].words), "like movies, you know.");
        assert!(blocks.iter().all(|block| block
            .words
            .iter()
            .all(|w| w.span.start >= block.seam_before.map_or(0, |s| s.at))));
    }

    /// The invariant the whole module exists to guarantee. Continuous speech is
    /// the adversarial case: the planner finds no silence, cuts hard, and
    /// prepends an overlap prefix — the arrangement that can overrun a naive
    /// target-only derivation.
    #[test]
    fn no_planned_chunk_can_exceed_the_decoder_limit() {
        let limit = 30 * SAMPLE_RATE_HZ as SampleIndex;
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 300];

        let chunks = plan_chunks_within(&audio, SAMPLE_RATE_HZ, limit);

        assert!(
            chunks.len() >= 10,
            "300 s must not fit in 10 chunks of 30 s"
        );
        for chunk in &chunks {
            let length = (chunk.end_sample - chunk.start_sample) as SampleIndex;
            assert!(
                length <= limit,
                "chunk of {length} samples overruns the {limit}-sample decoder"
            );
        }
    }

    /// The limit is honoured at every scale, not just the comfortable one.
    ///
    /// A sub-second limit must never round up through the seconds-based planner
    /// and hand the decoder more than it accepts.
    #[test]
    fn even_a_limit_smaller_than_the_planners_resolution_is_honoured() {
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 5];

        for limit in [1_u64, 800, 8_000, 16_000, 24_000] {
            let chunks = plan_chunks_within(&audio, SAMPLE_RATE_HZ, limit);
            assert_eq!(chunks[0].start_sample, 0, "limit {limit} lost the head");
            assert_eq!(
                chunks.last().unwrap().end_sample,
                audio.len(),
                "limit {limit} lost the tail"
            );
            for chunk in &chunks {
                let length = (chunk.end_sample - chunk.start_sample) as SampleIndex;
                assert!(
                    length <= limit.max(1),
                    "limit {limit} planned a {length}-sample chunk"
                );
            }
            for pair in chunks.windows(2) {
                assert!(pair[1].start_sample <= pair[0].end_sample, "gap at {limit}");
            }
        }
    }

    /// Silence-aware planning must still cover every sample: a gap would drop
    /// speech exactly the way the defect being fixed does.
    #[test]
    fn planned_chunks_cover_the_whole_recording() {
        let mut audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 200];
        // A breath pause the planner should prefer as a boundary.
        for sample in audio
            .iter_mut()
            .skip(SAMPLE_RATE_HZ as usize * 22)
            .take(SAMPLE_RATE_HZ as usize)
        {
            *sample = 0.0;
        }

        let chunks = plan_chunks_within(&audio, SAMPLE_RATE_HZ, 30 * SAMPLE_RATE_HZ as SampleIndex);

        assert_eq!(chunks[0].start_sample, 0);
        assert_eq!(chunks.last().unwrap().end_sample, audio.len());
        for pair in chunks.windows(2) {
            assert!(
                pair[1].start_sample <= pair[0].end_sample,
                "a gap between chunks silently drops speech"
            );
        }
    }

    /// A model that chunks internally must reach its runtime unchanged: one
    /// call, the caller's own window, nothing rewritten.
    #[test]
    fn a_self_chunking_model_is_called_exactly_once_with_its_own_window() {
        let audio = vec![0.1_f32; SAMPLE_RATE_HZ as usize * 300];
        let window = whole_window(audio.len());
        let mut calls = Vec::new();

        let words =
            decode_long_form::<()>(&audio, window, SAMPLE_RATE_HZ, None, |samples, given| {
                calls.push((samples.len(), given));
                Ok(vec![TimedWord::new("bonjour", 0, 1_000)])
            })
            .unwrap();

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, audio.len());
        assert_eq!(calls[0].1, window);
        assert_eq!(words_to_text(&words), "bonjour");
    }

    /// Audio already inside the limit takes the same single-call path.
    #[test]
    fn audio_within_the_limit_is_never_split() {
        let audio = vec![0.1_f32; SAMPLE_RATE_HZ as usize * 10];
        let mut calls = 0;

        decode_long_form::<()>(
            &audio,
            whole_window(audio.len()),
            SAMPLE_RATE_HZ,
            Some(30 * SAMPLE_RATE_HZ as SampleIndex),
            |_, _| {
                calls += 1;
                Ok(Vec::new())
            },
        )
        .unwrap();

        assert_eq!(calls, 1);
    }

    /// The regression this module exists for. A decoder that only ever
    /// transcribes its first 30 seconds — the observed behaviour of a
    /// fixed-length encoder handed a clip past its limit — must now be driven across the whole
    /// recording, and the words must come back in order without duplicates.
    #[test]
    fn a_fixed_length_decoder_now_covers_the_whole_recording() {
        let seconds = 180_usize;
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * seconds];
        let limit = 30 * SAMPLE_RATE_HZ as SampleIndex;
        let rate = SAMPLE_RATE_HZ as SampleIndex;

        // Emits one word per second of audio it is given, but — like the real
        // runtime — never past its trained length.
        let decode = |samples: &[f32], window: DecodeWindow| -> Result<Vec<TimedWord>, ()> {
            let honoured = (samples.len() as SampleIndex).min(limit);
            Ok((0..honoured / rate)
                .map(|index| {
                    let start = window.audio.start + index * rate;
                    TimedWord::new(format!("s{}", start / rate), start, start + rate)
                })
                .collect())
        };

        let window = whole_window(audio.len());
        let truncated = decode_long_form(&audio, window, SAMPLE_RATE_HZ, None, decode).unwrap();
        let complete =
            decode_long_form(&audio, window, SAMPLE_RATE_HZ, Some(limit), decode).unwrap();

        assert_eq!(truncated.len(), 30, "the unchunked call keeps its 30 s cap");
        assert_eq!(
            complete.len(),
            seconds,
            "chunking must recover every second of speech"
        );

        let spoken = complete
            .iter()
            .map(|word| word.span.start)
            .collect::<Vec<_>>();
        let mut sorted = spoken.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(spoken, sorted, "words must be ordered and never duplicated");
    }

    /// The report must describe the decode that actually happened: one call
    /// and no seams when nothing was split, and a seam between every pair of
    /// chunks when it was.
    #[test]
    fn the_report_describes_where_the_decode_was_cut() {
        let rate = SAMPLE_RATE_HZ as SampleIndex;
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 120];
        let window = whole_window(audio.len());

        let (_, whole) =
            decode_long_form_reporting::<()>(&audio, window, SAMPLE_RATE_HZ, None, |_, _| {
                Ok(Vec::new())
            })
            .unwrap();
        assert_eq!(whole.chunks, 1);
        assert!(whole.seams.is_empty());

        let (_, split) = decode_long_form_reporting::<()>(
            &audio,
            window,
            SAMPLE_RATE_HZ,
            Some(30 * rate),
            |_, _| Ok(Vec::new()),
        )
        .unwrap();
        assert!(split.chunks >= 4, "120 s cannot fit in 3 chunks of 30 s");
        assert_eq!(split.seams.len(), split.chunks - 1);
        assert!(split.seams.windows(2).all(|pair| pair[0].at < pair[1].at));
    }

    /// A word landing in a repeated head is counted as dropped, so a rising
    /// count can be noticed instead of silently eating a speaker's repetitions.
    #[test]
    fn words_removed_at_a_boundary_are_counted() {
        let rate = SAMPLE_RATE_HZ as SampleIndex;
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 120];

        let (_, stats) = decode_long_form_reporting::<()>(
            &audio,
            whole_window(audio.len()),
            SAMPLE_RATE_HZ,
            Some(30 * rate),
            |_, chunk| {
                // One word at the very start of every chunk: inside a repeated
                // head where one exists, kept otherwise.
                Ok(vec![TimedWord::new(
                    "mot",
                    chunk.audio.start,
                    chunk.audio.start + rate / 2,
                )])
            },
        )
        .unwrap();

        assert!(
            stats.words_dropped_at_boundaries > 0,
            "a word inside a repeated head must be counted as dropped"
        );
    }

    /// The defect this resilience exists for. Cohere refuses a chunk holding
    /// more speech than its generation budget — "decode hit the
    /// context/generation cap" — and one refusal must not destroy the entire
    /// transcript.
    #[test]
    fn one_chunk_the_decoder_refuses_does_not_cost_the_recording() {
        let rate = SAMPLE_RATE_HZ as SampleIndex;
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 120];
        let mut refusals = 0;

        let (words, stats) = decode_long_form_reporting(
            &audio,
            whole_window(audio.len()),
            SAMPLE_RATE_HZ,
            Some(30 * rate),
            |samples, chunk| {
                // Refuses anything longer than 10 s, however often it is asked
                // — exactly a fixed generation budget.
                if samples.len() as SampleIndex > 10 * rate {
                    refusals += 1;
                    return Err("generation cap");
                }
                Ok(vec![TimedWord::new(
                    "mot",
                    chunk.audio.start,
                    chunk.audio.start + rate / 2,
                )])
            },
        )
        .unwrap();

        assert!(refusals > 0, "the refusal must actually have happened");
        assert!(
            !words.is_empty(),
            "a refused chunk must not empty the whole transcript"
        );
        assert!(
            stats.retried_chunks > 0,
            "a refusal must be retried smaller"
        );
        assert!(
            stats.failed_spans.is_empty(),
            "halving to 10 s or less must succeed here"
        );
    }

    /// When even the smallest split is refused, the span is recorded as lost
    /// and everything else still comes back.
    #[test]
    fn a_span_that_can_never_be_decoded_is_reported_and_skipped() {
        let rate = SAMPLE_RATE_HZ as SampleIndex;
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 60];

        let (words, stats) = decode_long_form_reporting(
            &audio,
            whole_window(audio.len()),
            SAMPLE_RATE_HZ,
            Some(30 * rate),
            |samples, chunk| {
                // The first chunk is refused at every size; the rest decode.
                if chunk.audio.start < 20 * rate {
                    return Err("always refused");
                }
                Ok(vec![TimedWord::new(
                    "mot",
                    chunk.audio.start,
                    chunk.audio.start + (samples.len() as SampleIndex).min(rate),
                )])
            },
        )
        .unwrap();

        assert!(!stats.failed_spans.is_empty(), "the loss must be reported");
        assert!(!words.is_empty(), "the rest of the recording must survive");
    }

    /// A preview window asked for its eligible zone only. Chunking must not
    /// smuggle back the words the caller deliberately excluded.
    #[test]
    fn chunking_never_widens_what_the_caller_asked_for() {
        let audio = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 90];
        let rate = SAMPLE_RATE_HZ as SampleIndex;
        let window = DecodeWindow {
            audio: SampleSpan::new(0, 90 * rate),
            context: SampleSpan::new(0, 40 * rate),
            eligible: SampleSpan::new(40 * rate, 80 * rate),
            unstable_tail: SampleSpan::new(80 * rate, 90 * rate),
        };

        let words = decode_long_form::<()>(
            &audio,
            window,
            SAMPLE_RATE_HZ,
            Some(30 * rate),
            |samples, given| {
                Ok((0..samples.len() as SampleIndex / rate)
                    .map(|index| {
                        let start = given.audio.start + index * rate;
                        TimedWord::new("mot", start, start + rate)
                    })
                    .collect())
            },
        )
        .unwrap();

        assert!(!words.is_empty());
        for word in &words {
            assert!(
                word.span.start >= 40 * rate && word.span.end <= 80 * rate,
                "a word outside the requested eligible zone leaked through"
            );
        }
    }
}
