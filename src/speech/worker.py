"""Private v1 worker: float32 little-endian PCM in, bounded NDJSON events out.

The parent owns FFmpeg and both process lifetimes. No network calls or model
downloads happen here. Input draining and VAD continue during offline decoding.
"""
import array
import collections
import json
import math
import os
import struct
import sys
import threading
import time
import unicodedata

RATE = 16000
WINDOW = 512
FRAME_HEADER = struct.Struct("<QI")
MAX_FRAMED_SAMPLES = RATE
MAX_TOKENS = 16384

# Both presets share the SenseVoice graph, inputs, and vocabulary.
SENSE_VOICE = frozenset({"sensevoice-small-int8", "sensevoice-small-yue-int8"})
OFFICIAL_SENSE_VOICE = "sensevoice-small-int8"

SENTENCE_PUNCT = frozenset("。！？.!?;；…")
CLAUSE_PUNCT = frozenset("，,、：:—")
OPENING_PUNCT = frozenset("([{\"“‘（《「『【〈〔")


def clean_text(text):
    """Strip control characters and collapse whitespace."""
    out = []
    last_space = True
    for ch in text:
        if ch in ("\r", "\n", "\t") or ch.isspace():
            if not last_space:
                out.append(" ")
                last_space = True
            continue
        if unicodedata.category(ch).startswith("C"):
            continue
        out.append(ch)
        last_space = False
    return "".join(out).strip()


def has_speech_content(text):
    """Return True if text has at least one Unicode letter or number."""
    for ch in text:
        cat = unicodedata.category(ch)
        if cat and cat[0] in ("L", "N"):
            return True
    return False


def is_all_zero(samples):
    """Skip all-zero PCM slices so silence never triggers recognizer hallucination."""
    if not len(samples):
        return True
    if hasattr(samples, "any"):
        return not bool(samples.any())
    return not any(samples)


def silero_vad_params(model, vad_profile):
    """Return (threshold, min_silence_duration, min_speech_duration)."""
    if model == OFFICIAL_SENSE_VOICE and vad_profile == "high-recall":
        return 0.30, 0.5, 0.12
    return 0.5, 0.5, 0.25


def silero_max_speech_duration(model, max_segment_secs, offline):
    """Keep offline SenseVoice VAD at >=8s and split post-ASR via token timestamps.

    Direct live and delayed synced live keep the caller's latency budget.
    """
    if offline and model in SENSE_VOICE:
        return max(8, max_segment_secs)
    return max_segment_secs


def _is_latin_or_digit(ch):
    if "0" <= ch <= "9":
        return True
    if ("a" <= ch <= "z") or ("A" <= ch <= "Z"):
        return True
    cat = unicodedata.category(ch)
    if not cat:
        return False
    if cat[0] == "N":
        return True
    if cat[0] == "L":
        return "LATIN" in unicodedata.name(ch, "")
    return False


def _is_punct(ch):
    cat = unicodedata.category(ch)
    return bool(cat) and cat[0] == "P"


def _is_word_safe_cut(tokens, cut):
    if cut <= 0 or cut >= len(tokens):
        return False
    prev = tokens[cut - 1]
    nxt = tokens[cut]
    if not prev or not nxt:
        return True
    last_ch = prev[-1]
    first_ch = nxt[0]
    if last_ch.isspace() or first_ch.isspace():
        return True
    # Protect decimal and thousands separators (e.g. 3.14, 1,000).
    if last_ch in (".", ",") and first_ch.isdigit():
        return False
    if last_ch.isdigit() and first_ch in (".", ",") and cut + 1 < len(tokens):
        if tokens[cut + 1] and tokens[cut + 1][0].isdigit():
            return False
    # Protect contractions and hyphenated terms (e.g. don't, co-op).
    if first_ch in ("'", "’", "-"):
        return False
    if last_ch in ("'", "’", "-") and _is_latin_or_digit(first_ch):
        return False
    # Keep opening quotes/brackets with the following word and closing/trailing
    # punctuation with the preceding word.
    if last_ch in OPENING_PUNCT:
        return False
    if _is_punct(first_ch) and first_ch not in OPENING_PUNCT:
        return False
    # Never cut inside a Latin/alphanumeric BPE word.
    if _is_latin_or_digit(last_ch) and _is_latin_or_digit(first_ch):
        return False
    return True


def _timestamps_valid_for_clip(full_text, tokens, timestamps, seg_dur_secs):
    if not tokens or not timestamps:
        return False
    n = len(tokens)
    if n < 1 or n > MAX_TOKENS or len(timestamps) != n:
        return False
    prev = -1.0
    for i, ts in enumerate(timestamps):
        try:
            val = float(ts)
        except (TypeError, ValueError):
            return False
        if not math.isfinite(val) or val < -0.05 or val > seg_dur_secs + 0.50:
            return False
        if i > 0 and val < prev - 0.001:
            return False
        prev = val
    return clean_text("".join(tokens)) == full_text


def _timestamps_reliable(full_text, tokens, timestamps, seg_dur_secs):
    if not _timestamps_valid_for_clip(full_text, tokens, timestamps, seg_dur_secs):
        return False
    if len(tokens) < 2:
        return False
    return float(timestamps[-1]) - float(timestamps[0]) > 0.05


BOUNDARY_CONTEXT_MS = 1000


def _extract_word_spans(start_ms, end_ms, raw_text, tokens, timestamps):
    """Return (tok_ms, words) where each word is (lo, hi, first_sp_ms, last_sp_ms, norm)."""
    full_text = clean_text(raw_text)
    if not has_speech_content(full_text) or end_ms <= start_ms:
        return None
    seg_dur_secs = (end_ms - start_ms) / 1000.0
    if not _timestamps_valid_for_clip(full_text, tokens, timestamps, seg_dur_secs):
        return None
    n = len(tokens)
    tok_ms = []
    for i, ts in enumerate(timestamps):
        ms = start_ms + int(round(float(ts) * 1000.0))
        ms = max(start_ms, min(end_ms, ms))
        if i > 0 and ms < tok_ms[-1]:
            ms = tok_ms[-1]
        tok_ms.append(ms)

    cuts = [0]
    for c in range(1, n):
        if _is_word_safe_cut(tokens, c):
            cuts.append(c)
    cuts.append(n)

    words = []
    for k in range(len(cuts) - 1):
        lo, hi = cuts[k], cuts[k + 1]
        first_sp = -1
        last_sp = -1
        for idx in range(lo, hi):
            if has_speech_content(tokens[idx]):
                if first_sp < 0:
                    first_sp = idx
                last_sp = idx
        if last_sp < 0:
            continue
        text = clean_text("".join(tokens[lo:hi]))
        norm = "".join(ch.lower() for ch in text if has_speech_content(ch))
        words.append((lo, hi, tok_ms[first_sp], tok_ms[last_sp], norm))
    if not words:
        return None
    return (tok_ms, words)


def _word_match_score(w_norm, t_norm, side):
    if not w_norm or not t_norm:
        return -40
    if w_norm == t_norm:
        return 100
    if min(len(w_norm), len(t_norm)) >= 2:
        if side == "left" and (w_norm.endswith(t_norm) or t_norm.endswith(w_norm)):
            return 60
        if side == "right" and (w_norm.startswith(t_norm) or t_norm.startswith(w_norm)):
            return 60
    return -40


def _align_boundary_cut(full_words, canon_left, canon_right, boundary_ms, is_left_window):
    """Map the shared canonical boundary split onto full_words cleanly.

    Both adjacent windows run the exact same canonical [B-1s, B+1s) slice so
    (canon_left, canon_right) has 0ms jitter between left and right windows.
    When one canonical side is empty (e.g. due to slice-edge ASR truncation),
    anchor the split on a reliable sequence match of the non-empty side rather
    than transferring an entire 1s band; fall back to `boundary_ms` when
    evidence is insufficient.
    """
    n = len(full_words)
    fallback = next((i for i, w in enumerate(full_words) if w[3] >= boundary_ms), n)
    if not canon_left and not canon_right:
        return fallback

    if not canon_left:
        right_target = [w[4] for w in canon_right[:3]]
        anchor_t = canon_right[0][2]
        best_c = None
        best_score = (-(10**9), -(10**9))
        for c in range(0, n):
            if abs(full_words[c][2] - anchor_t) > 450:
                continue
            if full_words[c][3] < boundary_ms - 450:
                continue
            if c > 0 and full_words[c - 1][3] > boundary_ms + 450:
                continue
            first_score = _word_match_score(full_words[c][4], right_target[0], "right")
            if first_score <= 0:
                continue
            m = min(len(right_target), n - c)
            score = first_score
            for k in range(1, m):
                score += _word_match_score(full_words[c + k][4], right_target[k], "right")
            min_required = 60 if m == 1 else 100
            if score < min_required:
                continue
            cand = (score, -abs(full_words[c][2] - anchor_t))
            if cand > best_score:
                best_score = cand
                best_c = c
        return best_c if best_c is not None else fallback

    if not canon_right:
        left_target = [w[4] for w in canon_left[-3:]]
        anchor_t = canon_left[-1][3]
        best_c = None
        best_score = (-(10**9), -(10**9))
        for c in range(1, n + 1):
            if abs(full_words[c - 1][3] - anchor_t) > 450:
                continue
            if full_words[c - 1][3] > boundary_ms + 450:
                continue
            if c < n and full_words[c][2] < boundary_ms - 450:
                continue
            first_score = _word_match_score(full_words[c - 1][4], left_target[-1], "left")
            if first_score <= 0:
                continue
            m = min(len(left_target), c)
            score = first_score
            for k in range(2, m + 1):
                score += _word_match_score(full_words[c - k][4], left_target[-k], "left")
            min_required = 60 if m == 1 else 100
            if score < min_required:
                continue
            cand = (score, -abs(full_words[c - 1][3] - anchor_t))
            if cand > best_score:
                best_score = cand
                best_c = c
        return best_c if best_c is not None else fallback

    left_target = [w[4] for w in canon_left[-3:]]
    right_target = [w[4] for w in canon_right[:3]]
    split_time = (canon_left[-1][3] + canon_right[0][2]) // 2
    starts_aligned = abs(canon_left[0][2] - full_words[0][2]) <= 350
    ends_aligned = abs(canon_right[-1][3] - full_words[-1][3]) <= 350

    best_c = None
    best_score = (-(10**9), -(10**9))
    for c in range(0, n + 1):
        prev_t = full_words[c - 1][3] if c > 0 else boundary_ms - BOUNDARY_CONTEXT_MS
        next_t = full_words[c][2] if c < n else boundary_ms + BOUNDARY_CONTEXT_MS
        if c > 0 and prev_t > boundary_ms + 450:
            continue
        if c < n and next_t < boundary_ms - 450:
            continue

        score = 0
        for k in range(1, min(len(left_target), c) + 1):
            score += _word_match_score(full_words[c - k][4], left_target[-k], "left")
        for k in range(0, min(len(right_target), n - c)):
            score += _word_match_score(full_words[c + k][4], right_target[k], "right")
        if not is_left_window and starts_aligned and c == len(canon_left):
            score += 20
        if is_left_window and ends_aligned and (n - c) == len(canon_right):
            score += 20
        cut_mid = (prev_t + next_t) // 2
        cand = (score, -abs(cut_mid - split_time))
        if cand > best_score:
            best_score = cand
            best_c = c

    if best_c is None or best_score[0] <= 0:
        return fallback
    return best_c


def clip_tokens_to_window(
    start_ms, end_ms, raw_text, tokens, timestamps, clip_start_ms, clip_end_ms,
    boundary_resolver=None, total_ms=None,
):
    """Attribute a context-decoded utterance to [clip_start_ms, clip_end_ms).

    Preserves full acoustic context during ASR and decides ownership after
    decoding on word-safe token boundaries. When `boundary_resolver` is given,
    both adjacent windows share the canonical [B-1s, B+1s) boundary decision so
    token timestamp jitter cannot double-drop or duplicate boundary words.
    Falls back to intact-utterance midpoint ownership when timestamps are
    unavailable or unreliable.
    """
    full_text = clean_text(raw_text)
    if not has_speech_content(full_text) or end_ms <= start_ms:
        return None
    if clip_start_ms is None or clip_end_ms is None or clip_end_ms <= clip_start_ms:
        return (start_ms, end_ms, full_text, tokens, timestamps)
    if start_ms >= clip_start_ms and end_ms <= clip_end_ms:
        return (start_ms, end_ms, full_text, tokens, timestamps)

    extracted = _extract_word_spans(start_ms, end_ms, raw_text, tokens, timestamps)
    if extracted is None:
        mid = (start_ms + end_ms) // 2
        if clip_start_ms <= mid < clip_end_ms:
            return (start_ms, end_ms, full_text, None, None)
        return None

    tok_ms, words = extracted
    n = len(tokens)
    w_lo = 0
    w_hi = len(words)

    if clip_start_ms > 0 and start_ms < clip_start_ms:
        canon = boundary_resolver(clip_start_ms) if boundary_resolver is not None else None
        if canon is not None:
            w_lo = _align_boundary_cut(
                words, canon[0], canon[1], clip_start_ms, is_left_window=False
            )
        else:
            w_lo = next((i for i, w in enumerate(words) if w[3] >= clip_start_ms), len(words))

    has_right_neighbor = total_ms is None or clip_end_ms < total_ms
    if has_right_neighbor and end_ms > clip_end_ms:
        canon = boundary_resolver(clip_end_ms) if boundary_resolver is not None else None
        if canon is not None:
            w_hi = _align_boundary_cut(
                words, canon[0], canon[1], clip_end_ms, is_left_window=True
            )
        else:
            w_hi = next((i for i, w in enumerate(words) if w[3] >= clip_end_ms), len(words))

    if w_lo >= w_hi:
        return None

    k_lo = words[w_lo][0]
    k_hi = words[w_hi - 1][1]
    kept_toks = list(tokens[k_lo:k_hi])
    kept_text = clean_text("".join(kept_toks))
    if not has_speech_content(kept_text):
        return None

    first_sp = next(i for i in range(k_lo, k_hi) if has_speech_content(tokens[i]))
    last_sp = next(i for i in range(k_hi - 1, k_lo - 1, -1) if has_speech_content(tokens[i]))

    if k_lo == 0:
        seg_s = max(clip_start_ms, start_ms)
        if start_ms < clip_start_ms:
            seg_s = max(clip_start_ms, tok_ms[first_sp] - 150)
    else:
        seg_s = max(clip_start_ms, tok_ms[k_lo])

    if k_hi == n:
        seg_e = min(clip_end_ms, end_ms)
        if end_ms > clip_end_ms:
            seg_e = min(clip_end_ms, tok_ms[last_sp] + 500)
    else:
        seg_e = min(clip_end_ms, tok_ms[k_hi])

    seg_s = max(clip_start_ms, min(clip_end_ms - 1, seg_s))
    seg_e = max(seg_s + 1, min(clip_end_ms, seg_e))
    rel_ts = [max(0.0, (tok_ms[i] - seg_s) / 1000.0) for i in range(k_lo, k_hi)]
    return (seg_s, seg_e, kept_text, kept_toks, rel_ts)


def _adaptive_pause_threshold(tok_ms):
    deltas = sorted(
        tok_ms[i] - tok_ms[i - 1]
        for i in range(1, len(tok_ms))
        if tok_ms[i] > tok_ms[i - 1]
    )
    if not deltas:
        return 450
    median = deltas[len(deltas) // 2]
    return max(450, median + 250)


def _boundary_tier(prev_tok, gap_ms, pause_thresh):
    stripped = prev_tok.rstrip()
    if stripped:
        tail = stripped[-1]
        if tail in SENTENCE_PUNCT:
            return 3
        if tail in CLAUSE_PUNCT:
            return 2
    if gap_ms >= pause_thresh:
        return 1
    return 0


def split_by_token_timestamps(start_ms, end_ms, max_dur_ms, text, tokens, timestamps):
    """Split a decoded segment to <= max_dur_ms using token timestamps and DP.

    Returns a list of (seg_start_ms, seg_end_ms, seg_text). Falls back to the
    intact utterance whenever timestamps are absent/unreliable or an atomic unit
    cannot be split without breaking a word or number.
    """
    full_text = clean_text(text)
    if not has_speech_content(full_text) or end_ms <= start_ms:
        return []
    if max_dur_ms <= 0 or end_ms - start_ms <= max_dur_ms:
        return [(start_ms, end_ms, full_text)]

    seg_dur_secs = (end_ms - start_ms) / 1000.0
    if not _timestamps_reliable(full_text, tokens, timestamps, seg_dur_secs):
        return [(start_ms, end_ms, full_text)]

    n = len(tokens)
    tok_ms = []
    for i, ts in enumerate(timestamps):
        ms = start_ms + int(round(float(ts) * 1000.0))
        ms = max(start_ms, min(end_ms, ms))
        if i > 0 and ms < tok_ms[-1]:
            ms = tok_ms[-1]
        tok_ms.append(ms)

    has_speech = [False] * n
    speech_prefix = [0] * (n + 1)
    prev_speech_ms = [start_ms] * (n + 1)
    first_speech = -1
    last_speech = -1
    for i, tok in enumerate(tokens):
        speech_prefix[i + 1] = speech_prefix[i]
        prev_speech_ms[i + 1] = prev_speech_ms[i]
        if has_speech_content(tok):
            has_speech[i] = True
            speech_prefix[i + 1] += 1
            prev_speech_ms[i + 1] = tok_ms[i]
            if first_speech < 0:
                first_speech = i
            last_speech = i
    if first_speech < 0:
        return []

    lead_margin = 150
    tail_margin = 500
    eff_start = start_ms
    if tok_ms[first_speech] - start_ms > lead_margin:
        eff_start = tok_ms[first_speech] - lead_margin
    eff_end = end_ms
    if end_ms - tok_ms[last_speech] > tail_margin:
        eff_end = tok_ms[last_speech] + tail_margin
    if eff_end <= eff_start:
        eff_start, eff_end = start_ms, end_ms
    if eff_end - eff_start <= max_dur_ms:
        return [(eff_start, eff_end, full_text)]

    def range_has_speech(lo, hi):
        return lo < hi and speech_prefix[hi] > speech_prefix[lo]

    cuts = [0]
    for c in range(1, n):
        if _is_word_safe_cut(tokens, c) and range_has_speech(0, c) and range_has_speech(c, n):
            cuts.append(c)
    cuts.append(n)

    m = len(cuts) - 1
    if m <= 1:
        return [(eff_start, eff_end, full_text)]

    pause_thresh = _adaptive_pause_threshold(tok_ms)
    pause_trim = 250

    b_start = [eff_start] * (m + 1)
    b_start[m] = eff_end
    b_tier = [0] * (m + 1)
    b_gap = [0] * (m + 1)
    b_prev = [eff_start] * (m + 1)
    for k in range(1, m):
        c = cuts[k]
        st = max(eff_start, min(eff_end - 1, tok_ms[c]))
        b_start[k] = st
        prev_t = tok_ms[c - 1]
        if not has_speech[c - 1] and prev_t - prev_speech_ms[c] > tail_margin:
            prev_t = prev_speech_ms[c] + tail_margin
        if prev_t > st:
            prev_t = st
        b_prev[k] = prev_t
        gap = max(0, st - prev_t)
        b_gap[k] = gap
        b_tier[k] = _boundary_tier(tokens[c - 1], gap, pause_thresh)

    def piece_end(i, j):
        if j == m:
            return eff_end
        p_start = b_start[i]
        nxt = b_start[j]
        gap = b_gap[j]
        p_end = nxt
        if gap > pause_trim and (gap >= pause_thresh or b_tier[j] >= 2 or nxt - p_start > max_dur_ms):
            p_end = min(nxt, b_prev[j] + pause_trim)
        if p_end <= p_start:
            p_end = min(nxt, p_start + 1)
        return p_end

    total_dur = eff_end - eff_start
    min_cues = max(1, (total_dur + max_dur_ms - 1) // max_dur_ms)
    ideal_dur = total_dur / min_cues
    min_good_dur = min(max_dur_ms // 3, 1200)

    def cut_cost(k):
        if k == m:
            return 0
        tier = b_tier[k]
        if tier == 3:
            return 0
        if tier == 2:
            return 350
        if tier == 1:
            return max(450, 800 - (b_gap[k] - pause_thresh) // 4)
        return 2200

    def edge_cost(j, dur):
        cost = 1000 + cut_cost(j)
        if dur > max_dur_ms:
            cost += 1_000_000 + (dur - max_dur_ms) * 100
        elif min_good_dur > 0 and dur < min_good_dur:
            frac = (min_good_dur - dur) / min_good_dur
            cost += 1500 + int(8000 * frac * frac)
        diff = (dur - ideal_dur) / max_dur_ms
        cost += int(300 * diff * diff)
        return cost

    inf = 1 << 60
    dp = [inf] * (m + 1)
    dp[m] = 0
    nxt_cut = [-1] * (m + 1)
    nxt_end = [eff_end] * (m + 1)

    for i in range(m - 1, -1, -1):
        p_start = b_start[i]
        had_positive = False
        for j in range(i + 1, m + 1):
            if j < m and b_start[j] <= p_start:
                continue
            if not range_has_speech(cuts[i], cuts[j]):
                continue
            first_reachable = not had_positive
            had_positive = True
            p_end = piece_end(i, j)
            dur = p_end - p_start
            if dur > max_dur_ms and not first_reachable:
                if j < m and b_prev[j] - p_start > max_dur_ms:
                    break
                continue
            if dp[j] >= inf:
                continue
            cand = edge_cost(j, dur) + dp[j]
            if cand < dp[i]:
                dp[i] = cand
                nxt_cut[i] = j
                nxt_end[i] = p_end

    if nxt_cut[0] < 0:
        return [(eff_start, eff_end, full_text)]

    out = []
    idx = 0
    while idx < m:
        j = nxt_cut[idx]
        if j <= idx or j > m:
            seg_toks = tokens[cuts[idx]:n]
            seg_s, seg_e = b_start[idx], eff_end
            idx = m
        else:
            seg_toks = tokens[cuts[idx]:cuts[j]]
            seg_s, seg_e = b_start[idx], nxt_end[idx]
            idx = j
        piece_text = clean_text("".join(seg_toks))
        if not has_speech_content(piece_text):
            continue
        if out and seg_s < out[-1][1]:
            seg_s = out[-1][1]
        seg_e = min(seg_e, eff_end)
        if seg_e <= seg_s:
            if seg_s < eff_end:
                seg_e = seg_s + 1
            elif eff_end > start_ms:
                seg_s = eff_end - 1
                seg_e = eff_end
        out.append((seg_s, seg_e, piece_text))

    return out if out else [(start_ms, end_ms, full_text)]


def decode_and_split(
    recognizer, samples, start_ms, end_ms, max_dur_ms, allow_split,
    clip_start_ms=None, clip_end_ms=None, boundary_resolver=None, total_ms=None,
):
    """Decode one PCM slice and return filtered (start_ms, end_ms, text) tuples."""
    if is_all_zero(samples):
        return []
    stream = recognizer.create_stream()
    stream.accept_waveform(RATE, samples)
    recognizer.decode_stream(stream)
    res = stream.result
    raw_text = getattr(res, "text", "") or ""
    tokens = getattr(res, "tokens", None)
    timestamps = getattr(res, "timestamps", None)
    clipped = clip_tokens_to_window(
        start_ms, end_ms, raw_text, tokens, timestamps, clip_start_ms, clip_end_ms,
        boundary_resolver=boundary_resolver, total_ms=total_ms,
    )
    if clipped is None:
        return []
    seg_s, seg_e, seg_text, seg_toks, seg_ts = clipped
    if allow_split and max_dur_ms > 0:
        return split_by_token_timestamps(
            seg_s, seg_e, max_dur_ms, seg_text, seg_toks, seg_ts
        )
    if not has_speech_content(seg_text):
        return []
    return [(seg_s, max(seg_s + 1, seg_e), seg_text)]


class AudioQueue:
    """Bounded sample queue; preserve absolute positions across dropped audio."""

    def __init__(self, limit):
        self.limit = limit
        self.items = collections.deque()
        self.samples = 0
        self.closed = False
        self.condition = threading.Condition()

    def put(self, start, samples):
        with self.condition:
            self.items.append((start, samples))
            self.samples += len(samples)
            dropped = False
            while self.samples > self.limit and len(self.items) > 1:
                self.samples -= len(self.items.popleft()[1])
                dropped = True
            self.condition.notify()
            return dropped

    def get(self):
        with self.condition:
            self.condition.wait_for(lambda: self.items or self.closed)
            if not self.items:
                return None
            start, samples = self.items.popleft()
            self.samples -= len(samples)
            return start, samples

    def close(self):
        with self.condition:
            self.closed = True
            self.condition.notify_all()


def stale(end_sample, origin, now):
    return now - origin - end_sample / RATE > 30


def framed_lag_ms(end_sample, latest_sample):
    return max(0, (latest_sample - end_sample) * 1000 // RATE)


def read_exact(source, size):
    data = bytearray()
    while len(data) < size:
        chunk = source.read(size - len(data))
        if not chunk:
            break
        data.extend(chunk)
    return bytes(data)


def read_framed_pcm(source, pcm, latest_sample, emit):
    """Read offset-framed float32 PCM chunks while preserving absolute offsets."""
    while True:
        header = read_exact(source, FRAME_HEADER.size)
        if not header:
            break
        if len(header) != FRAME_HEADER.size:
            raise ValueError("truncated PCM frame header")
        start, count = FRAME_HEADER.unpack(header)
        if count == 0:
            break
        if count > MAX_FRAMED_SAMPLES:
            raise ValueError("oversized PCM frame")
        data = read_exact(source, count * 4)
        if len(data) != count * 4:
            raise ValueError("truncated PCM sample")
        samples = array.array("f")
        samples.frombytes(data)
        if sys.byteorder != "little":
            samples.byteswap()
        end = start + len(samples)
        if end > latest_sample[0]:
            latest_sample[0] = end
        for off in range(0, len(samples), WINDOW):
            piece = samples[off:off + WINDOW]
            if all(math.isfinite(sample) for sample in piece):
                pcm.put(start + off, piece)
            else:
                emit("gap")


def segment_stream(pcm, vad, speech, emit, np):
    """Accumulate contiguous PCM into exact WINDOW frames without mid-stream padding."""
    expected = None
    base = 0
    pending = array.array("f")

    def drain(max_end=None):
        while not vad.empty():
            item = vad.front
            samples = item.samples.copy()
            start = base + item.start
            vad.pop()
            if max_end is not None:
                if start >= max_end:
                    continue
                if start + len(samples) > max_end:
                    samples = samples[:max_end - start]
            if not len(samples):
                continue
            # Bound an unexpected oversized VAD result too.
            for cut in range(0, len(samples), 20 * RATE):
                chunk = samples[cut:cut + 20 * RATE]
                if speech.put(start + cut, chunk):
                    emit("gap")

    def feed_full_windows():
        nonlocal pending
        pos = 0
        limit = len(pending) - (len(pending) % WINDOW)
        while pos < limit:
            vad.accept_waveform(pending[pos:pos + WINDOW])
            pos += WINDOW
            drain()
        if pos:
            pending = pending[pos:]

    while True:
        item = pcm.get()
        if item is None:
            break
        start, samples = item
        if not len(samples):
            continue
        if expected is None:
            base = start
        elif start != expected:
            # Never stitch across a gap: flush already-fed speech, drop partial tail,
            # reset VAD, and re-anchor at the exact post-gap absolute sample offset.
            if pending:
                pending = array.array("f")
            vad.flush()
            drain(expected)
            vad.reset()
            base = start
            emit("gap")
        pending.extend(samples)
        expected = start + len(samples)
        feed_full_windows()

    if pending:
        frame = np.pad(pending, (0, WINDOW - len(pending)))
        vad.accept_waveform(frame)
        pending = array.array("f")
    vad.flush()
    drain(expected)


def read_pcm(source, pcm, origin, emit):
    """Skip corrupt frames while preserving the gap in absolute sample offsets."""
    offset = 0
    while True:
        data = source.read(WINDOW * 4)
        if not data:
            break
        if len(data) % 4:
            raise ValueError("truncated PCM sample")
        samples = array.array("f")
        samples.frombytes(data)
        if sys.byteorder != "little":
            samples.byteswap()
        if origin[0] is None:
            origin[0] = time.monotonic()
        if all(math.isfinite(sample) for sample in samples):
            pcm.put(offset, samples)
        else:
            emit("gap")
        offset += len(samples)


def run_file(source, vad, recognizer, emit, np, announce=True,
             max_segment_secs=0, allow_split=False,
             clip_start_ms=None, clip_end_ms=None):
    """Backpressure retains every sample, independent of wall clock or speed."""
    has_clip = clip_start_ms is not None and clip_end_ms is not None
    clip_lo = (int(clip_start_ms) * RATE) // 1000 if has_clip else 0
    clip_hi = (int(clip_end_ms) * RATE) // 1000 if has_clip else 0
    max_dur_ms = int(max_segment_secs) * 1000 if max_segment_secs > 0 else 0
    chunk_pcm = array.array("f") if has_clip else None
    canon_cache = {}

    def resolve_boundary(b_ms):
        if chunk_pcm is None:
            return None
        if b_ms in canon_cache:
            return canon_cache[b_ms]
        c_lo = max(0, (int(b_ms) - BOUNDARY_CONTEXT_MS) * RATE // 1000)
        c_hi = min(len(chunk_pcm), (int(b_ms) + BOUNDARY_CONTEXT_MS) * RATE // 1000)
        if c_hi <= c_lo:
            canon_cache[b_ms] = None
            return None
        slice_pcm = chunk_pcm[c_lo:c_hi]
        if is_all_zero(slice_pcm):
            canon_cache[b_ms] = ([], [])
            return canon_cache[b_ms]
        stream = recognizer.create_stream()
        stream.accept_waveform(RATE, slice_pcm)
        recognizer.decode_stream(stream)
        res = stream.result
        raw_text = getattr(res, "text", "") or ""
        tokens = getattr(res, "tokens", None)
        timestamps = getattr(res, "timestamps", None)
        extracted = _extract_word_spans(
            c_lo * 1000 // RATE,
            max(c_lo * 1000 // RATE + 1, c_hi * 1000 // RATE),
            raw_text,
            tokens,
            timestamps,
        )
        if extracted is None:
            val = ([], []) if not has_speech_content(clean_text(raw_text)) else None
        else:
            _, words = extracted
            val = ([w for w in words if w[3] < b_ms], [w for w in words if w[3] >= b_ms])
        canon_cache[b_ms] = val
        return val

    def drain(total_ms=None):
        while not vad.empty():
            item = vad.front
            samples = item.samples.copy()
            start = item.start
            vad.pop()
            if not len(samples) or start < 0:
                continue
            if has_clip:
                seg_end = start + len(samples)
                if seg_end <= clip_lo or start >= clip_hi:
                    continue
            # VAD may include a short tail beyond max_speech_duration.
            for cut in range(0, len(samples), 20 * RATE):
                chunk = samples[cut:cut + 20 * RATE]
                if is_all_zero(chunk):
                    continue
                start_ms = (start + cut) * 1000 // RATE
                end_ms = max(start_ms + 1, (start + cut + len(chunk)) * 1000 // RATE)
                if has_clip and (end_ms <= clip_start_ms or start_ms >= clip_end_ms):
                    continue
                emit("decoding")
                for seg_s, seg_e, seg_text in decode_and_split(
                    recognizer, chunk, start_ms, end_ms, max_dur_ms, allow_split,
                    clip_start_ms=clip_start_ms if has_clip else None,
                    clip_end_ms=clip_end_ms if has_clip else None,
                    boundary_resolver=resolve_boundary if has_clip else None,
                    total_ms=total_ms,
                ):
                    emit("segment", start_ms=seg_s, end_ms=seg_e,
                         text=seg_text, lag_ms=0)
                emit("listening")

    if announce:
        emit("ready")
    while True:
        data = source.read(WINDOW * 4)
        if not data:
            break
        if len(data) % 4:
            raise ValueError("truncated PCM sample")
        samples = array.array("f")
        samples.frombytes(data)
        if sys.byteorder != "little":
            samples.byteswap()
        if not all(math.isfinite(s) for s in samples):
            raise ValueError("invalid PCM sample")
        if chunk_pcm is not None:
            chunk_pcm.extend(samples)
        vad.accept_waveform(np.pad(samples, (0, WINDOW - len(samples))))
        if not has_clip:
            drain()
    vad.flush()
    total_ms = (len(chunk_pcm) * 1000 // RATE) if chunk_pcm is not None else None
    drain(total_ms=total_ms)
    emit("done")


def run_chunks(source, vad, recognizer, emit, np,
               max_segment_secs=0, allow_split=False):
    """Keep the model warm across bounded, independently seekable PCM windows."""
    emit("ready")
    for line in source:
        if len(line) > 16384:
            raise ValueError("invalid chunk request")
        request = json.loads(line)
        path = request["path"]
        if os.path.getsize(path) > 32 * RATE * 4 + 2048:
            raise ValueError("oversized PCM chunk")
        clip_start_ms = request.get("clip_start_ms")
        clip_end_ms = request.get("clip_end_ms")
        vad.reset()
        with open(path, "rb") as audio:
            run_file(
                audio, vad, recognizer, emit, np,
                announce=False,
                max_segment_secs=max_segment_secs,
                allow_split=allow_split,
                clip_start_ms=clip_start_ms,
                clip_end_ms=clip_end_ms,
            )


def emit_event(epoch, kind, **fields):
    # ASCII NDJSON remains writable under isolated Python's locale encoding.
    print(json.dumps(dict(v=1, epoch=epoch, type=kind, **fields),
                     ensure_ascii=True), flush=True)


def run(args):
    import numpy as np
    import sherpa_onnx as sherpa

    output_lock = threading.Lock()

    def emit(kind, **fields):
        with output_lock:
            emit_event(args["epoch"], kind, **fields)

    model_id = args["model"]
    model = args["model_dir"]
    common = dict(num_threads=args["threads"], provider="cpu")
    if model_id in SENSE_VOICE:
        recognizer = sherpa.OfflineRecognizer.from_sense_voice(
            model=os.path.join(model, "model.int8.onnx"),
            tokens=os.path.join(model, "tokens.txt"),
            language=args["language"], use_itn=True, **common)
    else:
        recognizer = sherpa.OfflineRecognizer.from_qwen3_asr(
            conv_frontend=os.path.join(model, "conv_frontend.onnx"),
            encoder=os.path.join(model, "encoder.int8.onnx"),
            decoder=os.path.join(model, "decoder.int8.onnx"),
            tokenizer=os.path.join(model, "tokenizer"),
            feature_dim=128, max_total_len=768, max_new_tokens=256, **common)

    offline = bool(args.get("offline", False)) or bool(args.get("chunks", False))
    max_seg_secs = int(args["max_segment_secs"])
    allow_split = model_id in SENSE_VOICE
    threshold, min_silence, min_speech = silero_vad_params(
        model_id, args.get("vad_profile", "standard")
    )

    config = sherpa.VadModelConfig()
    config.silero_vad.model = args["vad"]
    config.silero_vad.threshold = threshold
    config.silero_vad.min_silence_duration = min_silence
    config.silero_vad.min_speech_duration = min_speech
    config.silero_vad.max_speech_duration = silero_max_speech_duration(
        model_id, max_seg_secs, offline
    )
    config.silero_vad.window_size = WINDOW
    config.sample_rate = RATE
    config.num_threads = 1
    vad = sherpa.VoiceActivityDetector(config, buffer_size_in_seconds=40)
    if args.get("chunks", False):
        run_chunks(
            sys.stdin.buffer, vad, recognizer, emit, np,
            max_segment_secs=max_seg_secs, allow_split=allow_split,
        )
        return
    if args.get("offline", False):
        run_file(
            sys.stdin.buffer, vad, recognizer, emit, np,
            max_segment_secs=max_seg_secs, allow_split=allow_split,
        )
        return
    framed = bool(args.get("framed", False))
    max_lag_ms = max(30000, int(args.get("max_lag_ms", 30000)))
    max_dur_ms = max_seg_secs * 1000
    pcm = AudioQueue(30 * RATE)
    speech = AudioQueue(20 * RATE)
    origin = [None]
    latest_sample = [0]
    failures = []

    def read():
        try:
            if framed:
                read_framed_pcm(sys.stdin.buffer, pcm, latest_sample, emit)
            else:
                read_pcm(sys.stdin.buffer, pcm, origin, emit)
        except Exception as exc:
            failures.append(str(exc))
        finally:
            pcm.close()

    def segment():
        try:
            segment_stream(pcm, vad, speech, emit, np)
        except Exception as exc:
            failures.append(str(exc))
        finally:
            speech.close()

    emit("ready")
    reader = threading.Thread(target=read, daemon=True)
    segmenter = threading.Thread(target=segment, daemon=True)
    reader.start()
    segmenter.start()
    while True:
        item = speech.get()
        if item is None:
            break
        start, samples = item
        if is_all_zero(samples):
            continue
        end = start + len(samples)
        if framed:
            if framed_lag_ms(end, latest_sample[0]) > max_lag_ms:
                emit("gap")
                continue
        elif stale(end, origin[0], time.monotonic()):
            emit("gap")
            continue
        emit("decoding")
        start_ms = start * 1000 // RATE
        end_ms = max(start_ms + 1, end * 1000 // RATE)
        pieces = decode_and_split(
            recognizer, samples, start_ms, end_ms, max_dur_ms, allow_split
        )
        if framed:
            lag = framed_lag_ms(end, latest_sample[0])
        else:
            lag = max(0, int((time.monotonic() - origin[0] - end / RATE) * 1000))
        if pieces and lag <= max_lag_ms:
            for seg_s, seg_e, seg_text in pieces:
                emit("segment", start_ms=seg_s, end_ms=seg_e,
                     text=seg_text, lag_ms=lag)
        elif lag > max_lag_ms:
            emit("gap")
        emit("listening")
    if failures:
        raise RuntimeError(failures[0])
    reader.join()
    segmenter.join()
    emit("done")


if __name__ == "__main__":
    try:
        run(json.loads(sys.argv[1]))
    except Exception as exc:
        # Native diagnostics use stderr; stdout is reserved for the protocol.
        print(str(exc), file=sys.stderr, flush=True)
        sys.exit(1)
