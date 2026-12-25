"""Deterministic worker queue tests; no speech packages or downloads needed."""
import importlib.util
import io
import json
import struct
import sys
import unittest
import types
import tempfile
from unittest.mock import patch
from pathlib import Path

sys.dont_write_bytecode = True

spec = importlib.util.spec_from_file_location(
    "worker", Path(__file__).parents[1] / "src/speech/worker.py")
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)


class Queues(unittest.TestCase):
    def test_unicode_segments_round_trip_through_ascii_stdout(self):
        output = io.BytesIO()
        stream = io.TextIOWrapper(output, encoding="ascii")
        with patch.object(sys, "stdout", stream):
            worker.emit_event(7, "segment", text="廣東話字幕 🎵")
        event = json.loads(output.getvalue().decode("ascii"))
        self.assertEqual(event["text"], "廣東話字幕 🎵")
        self.assertEqual((event["v"], event["epoch"], event["type"]),
                         (1, 7, "segment"))

    def test_dropped_audio_keeps_absolute_sample_positions(self):
        queue = worker.AudioQueue(6)
        self.assertFalse(queue.put(0, [1, 2, 3]))
        self.assertFalse(queue.put(3, [4, 5, 6]))
        self.assertTrue(queue.put(6, [7, 8, 9]))
        self.assertEqual(queue.samples, 6)
        self.assertEqual(queue.get(), (3, [4, 5, 6]))
        self.assertEqual(queue.get(), (6, [7, 8, 9]))
        queue.close()
        self.assertIsNone(queue.get())

    def test_expiry_is_based_on_audio_end_not_decode_start(self):
        self.assertFalse(worker.stale(160000, 100, 140))
        self.assertTrue(worker.stale(160000, 100, 140.001))

    def test_invalid_pcm_is_skipped_without_joining_audio_across_the_gap(self):
        for invalid in [float("nan"), float("inf"), -float("inf")]:
            frame = [0.1] * worker.WINDOW
            data = struct.pack("<" + "f" * worker.WINDOW, *frame)
            corrupt = struct.pack("<" + "f" * worker.WINDOW,
                                  invalid, *frame[1:])
            pcm = worker.AudioQueue(4 * worker.WINDOW)
            events = []
            origin = [None]
            worker.read_pcm(io.BytesIO(data + corrupt + data), pcm, origin,
                            events.append)
            self.assertEqual(events, ["gap"])
            self.assertIsNotNone(origin[0])
            self.assertEqual(pcm.get()[0], 0)
            self.assertEqual(pcm.get()[0], 2 * worker.WINDOW)
            pcm.close()
            self.assertIsNone(pcm.get())

    def test_file_mode_preserves_long_audio_and_flushes_final_speech(self):
        class Vad:
            def __init__(self):
                self.offset = 0
                self.pending = []
                self.waiting = []

            def accept_waveform(self, samples):
                # Keep the final frame buffered until flush().
                self.waiting.append(types.SimpleNamespace(
                    start=self.offset, samples=samples))
                self.offset += len(samples)
                if len(self.waiting) > 1:
                    self.pending.append(self.waiting.pop(0))

            def flush(self):
                self.pending.extend(self.waiting)
                self.waiting = []

            def empty(self):
                return not self.pending

            @property
            def front(self):
                return self.pending[0]

            def pop(self):
                self.pending.pop(0)

        class Recognizer:
            def create_stream(self):
                return types.SimpleNamespace(
                    result=types.SimpleNamespace(text="caption"),
                    accept_waveform=lambda rate, samples: None)

            def decode_stream(self, stream):
                pass

        frames = 1300  # More than 30 seconds: live queues would drop samples.
        data = struct.pack("<f", 0.1) * worker.WINDOW * frames
        vad = Vad()
        events = []
        np = types.SimpleNamespace(pad=lambda samples, padding: list(samples))
        worker.run_file(io.BytesIO(data), vad, Recognizer(),
                        lambda kind, **fields: events.append((kind, fields)), np)
        segments = [fields for kind, fields in events if kind == "segment"]
        self.assertEqual(len(segments), frames)
        self.assertEqual(segments[-1]["end_ms"],
                         frames * worker.WINDOW * 1000 // worker.RATE)
        self.assertEqual(events[0][0], "ready")
        self.assertEqual(events[-1][0], "done")
        self.assertFalse(any(kind == "gap" for kind, _ in events))

        class OversizedVad(Vad):
            def accept_waveform(self, samples):
                self.waiting.append(types.SimpleNamespace(
                    start=0, samples=[0.1] * (21 * worker.RATE)))

        events = []
        worker.run_file(io.BytesIO(data[:worker.WINDOW * 4]),
                        OversizedVad(), Recognizer(),
                        lambda kind, **fields: events.append((kind, fields)), np)
        segments = [fields for kind, fields in events if kind == "segment"]
        self.assertEqual([(s["start_ms"], s["end_ms"]) for s in segments],
                         [(0, 20000), (20000, 21000)])

    def test_truncated_sample_remains_a_framing_error(self):
        with self.assertRaisesRegex(ValueError, "truncated PCM"):
            worker.read_pcm(io.BytesIO(b"\x00"), worker.AudioQueue(512),
                            [None], lambda kind: None)

    def test_chunk_mode_reuses_model_and_resets_vad_for_each_window(self):
        resets = []
        vad = types.SimpleNamespace(reset=lambda: resets.append(True))
        recognizer = object()
        events = []
        def file_mode(audio, detector, model, emit, np, announce, **kwargs):
            self.assertIs(detector, vad)
            self.assertIs(model, recognizer)
            self.assertFalse(announce)
            self.assertEqual(audio.read(), b"\x00" * 16)
            emit("segment", start_ms=0, end_ms=1, text="caption")
            emit("done")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "chunk.pcm"
            path.write_bytes(b"\x00" * 16)
            line = json.dumps({"path": str(path)}).encode() + b"\n"
            with patch.object(worker, "run_file", file_mode):
                worker.run_chunks(io.BytesIO(line * 2), vad, recognizer,
                    lambda kind, **fields: events.append(kind), None)
        self.assertEqual(len(resets), 2)
        self.assertEqual(events, ["ready", "segment", "done", "segment", "done"])

    def test_framed_pcm_preserves_nonzero_offsets_gaps_and_media_lag(self):
        first_offset = 48000
        jumped_offset = 160000
        chunk1 = [0.25] * (worker.WINDOW + 100)
        chunk2 = [0.5] * 256
        payload = (
            worker.FRAME_HEADER.pack(first_offset, len(chunk1))
            + struct.pack("<" + "f" * len(chunk1), *chunk1)
            + worker.FRAME_HEADER.pack(jumped_offset, len(chunk2))
            + struct.pack("<" + "f" * len(chunk2), *chunk2)
            + worker.FRAME_HEADER.pack(0, 0)
        )
        pcm = worker.AudioQueue(10 * worker.WINDOW)
        latest = [0]
        events = []
        worker.read_framed_pcm(io.BytesIO(payload), pcm, latest, events.append)
        self.assertEqual(events, [])
        self.assertEqual(latest[0], jumped_offset + len(chunk2))
        s1, a1 = pcm.get()
        s2, a2 = pcm.get()
        s3, a3 = pcm.get()
        self.assertEqual((s1, len(a1)), (first_offset, worker.WINDOW))
        self.assertEqual((s2, len(a2)), (first_offset + worker.WINDOW, 100))
        self.assertEqual((s3, len(a3)), (jumped_offset, 256))
        pcm.close()
        self.assertIsNone(pcm.get())

        self.assertEqual(worker.framed_lag_ms(160000, 160000), 0)
        self.assertEqual(worker.framed_lag_ms(160000, 160000 + 8 * worker.RATE), 8000)

    def test_framed_pcm_rejects_truncation_and_oversized_chunks(self):
        with self.assertRaisesRegex(ValueError, "truncated PCM frame header"):
            worker.read_framed_pcm(io.BytesIO(b"\x01\x02"), worker.AudioQueue(512), [0], lambda _: None)
        with self.assertRaisesRegex(ValueError, "oversized PCM frame"):
            hdr = worker.FRAME_HEADER.pack(0, worker.MAX_FRAMED_SAMPLES + 1)
            worker.read_framed_pcm(io.BytesIO(hdr), worker.AudioQueue(512), [0], lambda _: None)
        with self.assertRaisesRegex(ValueError, "truncated PCM sample"):
            hdr = worker.FRAME_HEADER.pack(0, 4)
            worker.read_framed_pcm(io.BytesIO(hdr + b"\x00" * 8), worker.AudioQueue(512), [0], lambda _: None)
        # Non-finite sample in a framed chunk emits gap without dropping subsequent chunks.
        bad = worker.FRAME_HEADER.pack(1000, 2) + struct.pack("<ff", float("nan"), 0.1)
        good = worker.FRAME_HEADER.pack(2000, 2) + struct.pack("<ff", 0.1, 0.2)
        pcm = worker.AudioQueue(512)
        events = []
        worker.read_framed_pcm(io.BytesIO(bad + good), pcm, [0], events.append)
        self.assertEqual(events, ["gap"])
        self.assertEqual(pcm.get()[0], 2000)

    def test_segment_stream_accumulates_short_and_random_chunks_without_drift(self):
        import random

        class MockVad:
            def __init__(self):
                self.offset = 0
                self.accepted = []
                self.pending = []
                self.resets = 0
                self.flushes = 0

            def accept_waveform(self, samples):
                self.accepted.append(len(samples))
                self.pending.append(types.SimpleNamespace(
                    start=self.offset, samples=list(samples)))
                self.offset += len(samples)

            def flush(self):
                self.flushes += 1

            def reset(self):
                self.resets += 1
                self.offset = 0
                self.pending.clear()

            def empty(self):
                return not self.pending

            @property
            def front(self):
                return self.pending[0]

            def pop(self):
                return self.pending.pop(0)

        np = types.SimpleNamespace(
            pad=lambda samples, padding: list(samples) + [0.0] * padding[1]
        )

        # Compare identical 5000-sample audio split as 512, 384, 320, and random sizes.
        total = 5000
        rng = random.Random(42)
        random_sizes = []
        rem = total
        while rem > 0:
            sz = min(rem, rng.randint(1, 700))
            random_sizes.append(sz)
            rem -= sz

        def run_with_sizes(sizes, start_offset=0):
            pcm = worker.AudioQueue(100000)
            pos = start_offset
            for sz in sizes:
                pcm.put(pos, [0.1] * sz)
                pos += sz
            pcm.close()
            vad = MockVad()
            speech = worker.AudioQueue(100000)
            events = []
            worker.segment_stream(pcm, vad, speech, events.append, np)
            speech.close()
            out = []
            while True:
                item = speech.get()
                if item is None:
                    break
                out.append((item[0], len(item[1])))
            return vad, out, events

        def fixed_sizes(chunk_size):
            sizes = [chunk_size] * (total // chunk_size)
            if total % chunk_size:
                sizes.append(total % chunk_size)
            return sizes

        ref_vad, ref_out, ref_events = run_with_sizes(fixed_sizes(512), 16000)
        self.assertEqual(ref_events, [])
        self.assertTrue(all(n == worker.WINDOW for n in ref_vad.accepted))
        # Total speech samples emitted equals exact input count (tail pad clamped at EOF).
        self.assertEqual(sum(n for _, n in ref_out), total)
        self.assertEqual(ref_out[0][0], 16000)
        self.assertEqual(ref_out[-1][0] + ref_out[-1][1], 16000 + total)

        for sizes in [fixed_sizes(384), fixed_sizes(320), random_sizes]:
            vad, out, events = run_with_sizes(sizes, 16000)
            self.assertEqual(events, [])
            self.assertEqual(vad.accepted, ref_vad.accepted)
            self.assertEqual(out, ref_out)

    def test_segment_stream_does_not_stitch_across_gap_and_resets_absolute_offset(self):
        class MockVad:
            def __init__(self):
                self.offset = 0
                self.pending = []
                self.resets = 0

            def accept_waveform(self, samples):
                self.pending.append(types.SimpleNamespace(
                    start=self.offset, samples=list(samples)))
                self.offset += len(samples)

            def flush(self):
                pass

            def reset(self):
                self.resets += 1
                self.offset = 0
                self.pending.clear()

            def empty(self):
                return not self.pending

            @property
            def front(self):
                return self.pending[0]

            def pop(self):
                return self.pending.pop(0)

        np = types.SimpleNamespace(
            pad=lambda samples, padding: list(samples) + [0.0] * padding[1]
        )
        pcm = worker.AudioQueue(100000)
        # 512 + 200 samples before gap, then jump to 10000 with 600 samples.
        pcm.put(1000, [0.1] * 512)
        pcm.put(1512, [0.2] * 200)  # Partial tail right before gap must NOT stitch across gap.
        pcm.put(10000, [0.3] * 600)
        pcm.close()

        vad = MockVad()
        speech = worker.AudioQueue(100000)
        events = []
        worker.segment_stream(pcm, vad, speech, events.append, np)
        speech.close()

        out = []
        while True:
            item = speech.get()
            if item is None:
                break
            out.append((item[0], len(item[1])))
        self.assertEqual(events, ["gap"])
        self.assertEqual(vad.resets, 1)
        # Pre-gap full window [1000, 1512), then post-gap [10000, 10512) + EOF tail [10512, 10600).
        self.assertEqual(out, [(1000, 512), (10000, 512), (10512, 88)])

    def test_filters_all_zero_slices_and_non_speech_punctuation(self):
        self.assertTrue(worker.is_all_zero([0.0] * 16))
        self.assertFalse(worker.is_all_zero([0.0, 0.001, 0.0]))
        self.assertFalse(worker.has_speech_content("   ...，。！？—🎵  "))
        self.assertTrue(worker.has_speech_content("嗯"))
        self.assertTrue(worker.has_speech_content("OK"))
        self.assertTrue(worker.has_speech_content("1"))

        calls = []

        class CountingRecognizer:
            def __init__(self, text):
                self.text = text

            def create_stream(self):
                calls.append(True)
                return types.SimpleNamespace(
                    result=types.SimpleNamespace(text=self.text),
                    accept_waveform=lambda rate, samples: None,
                )

            def decode_stream(self, stream):
                pass

        # All-zero slice never invokes recognizer.
        self.assertEqual(
            worker.decode_and_split(CountingRecognizer("hello"), [0.0] * 512, 0, 1000, 8000, True),
            [],
        )
        self.assertEqual(calls, [])

        # Punctuation-only output is dropped; short valid speech is retained.
        self.assertEqual(
            worker.decode_and_split(CountingRecognizer("...，。！"), [0.1] * 512, 0, 1000, 8000, True),
            [],
        )
        self.assertEqual(
            worker.decode_and_split(CountingRecognizer("嗯。"), [0.1] * 512, 0, 1000, 8000, True),
            [(0, 1000, "嗯。")],
        )

    def test_vad_profile_and_max_speech_duration_scoping(self):
        self.assertEqual(
            worker.silero_vad_params("sensevoice-small-int8", "high-recall"),
            (0.30, 0.5, 0.12),
        )
        self.assertEqual(
            worker.silero_vad_params("sensevoice-small-int8", "standard"),
            (0.5, 0.5, 0.25),
        )
        # Non-official models always stay on conservative defaults.
        self.assertEqual(
            worker.silero_vad_params("sensevoice-small-yue-int8", "high-recall"),
            (0.5, 0.5, 0.25),
        )
        self.assertEqual(
            worker.silero_vad_params("qwen3-asr-0.6b-int8", "high-recall"),
            (0.5, 0.5, 0.25),
        )
        # Offline SenseVoice uses >=8s VAD context; direct/delayed live keep caller budget.
        self.assertEqual(worker.silero_max_speech_duration("sensevoice-small-int8", 3, True), 8)
        self.assertEqual(worker.silero_max_speech_duration("sensevoice-small-yue-int8", 4, True), 8)
        self.assertEqual(worker.silero_max_speech_duration("sensevoice-small-int8", 12, True), 12)
        self.assertEqual(worker.silero_max_speech_duration("sensevoice-small-int8", 4, False), 4)
        self.assertEqual(worker.silero_max_speech_duration("qwen3-asr-0.6b-int8", 4, True), 4)

    def test_token_timestamp_dp_split_prefers_punctuation_and_protects_words(self):
        # 8s utterance with sentence break at 3.8s; max_dur = 4500ms.
        tokens = ["Hello", " ", "world", ".", " ", "Next", " ", "sentence", " ", "3", ".", "14", "."]
        timestamps = [0.2, 0.6, 0.8, 1.5, 3.6, 4.0, 4.4, 4.8, 5.6, 6.0, 6.2, 6.4, 7.2]
        text = "Hello world. Next sentence 3.14."
        pieces = worker.split_by_token_timestamps(0, 8000, 4500, text, tokens, timestamps)
        self.assertEqual([t for _, _, t in pieces], ["Hello world.", "Next sentence 3.14."])
        for s, e, _ in pieces:
            self.assertLessEqual(e - s, 4500)
            self.assertGreater(e, s)
        self.assertLessEqual(pieces[0][1], pieces[1][0])

        # Unreliable / missing timestamps preserve full text intact.
        fallback = worker.split_by_token_timestamps(0, 8000, 4000, text, None, None)
        self.assertEqual(fallback, [(0, 8000, text)])
        mismatch = worker.split_by_token_timestamps(0, 8000, 4000, text, ["wrong", "tok"], [0.5, 7.5])
        self.assertEqual(mismatch, [(0, 8000, text)])

        # Drifted trailing punctuation does not force a false split.
        drifted = worker.split_by_token_timestamps(
            0, 6000, 4000, "你好。", ["你", "好", "。"], [0.5, 1.2, 5.8]
        )
        self.assertEqual(len(drifted), 1)
        self.assertEqual(drifted[0][2], "你好。")
        self.assertLessEqual(drifted[0][1] - drifted[0][0], 4000)

        # Indivisible long decimal/word exceeding max_dur is kept intact without truncation.
        atomic = worker.split_by_token_timestamps(
            0, 5000, 2000, "1,000,000", ["1", ",", "000", ",", "000"], [0.2, 1.0, 2.0, 3.5, 4.5]
        )
        self.assertEqual(len(atomic), 1)
        self.assertEqual(atomic[0][2], "1,000,000")

    def test_run_file_preserves_context_pcm_and_clips_on_word_boundaries(self):
        class SpanVad:
            def __init__(self, start_s, dur_s):
                self.start_s = start_s
                self.dur_s = dur_s
                self.pending = []
                self.emitted = False

            def accept_waveform(self, samples):
                pass

            def flush(self):
                if not self.emitted:
                    self.emitted = True
                    self.pending.append(types.SimpleNamespace(
                        start=int(self.start_s * worker.RATE),
                        samples=[0.2] * int(self.dur_s * worker.RATE),
                    ))

            def empty(self):
                return not self.pending

            @property
            def front(self):
                return self.pending[0]

            def pop(self):
                self.pending.pop(0)

        # Simulate adjacent 15s windows with 1s context:
        # Utterance at absolute [14.4s, 16.0s): "Welcome to our podcast."
        # Tokens: Welcome [14.4..14.85], to [14.90], our [15.10], podcast. [15.40..15.80]
        tokens = ["We", "l", "com", "e", " to", " our", " podcast", "."]
        vad_rel_ts = [0.00, 0.15, 0.30, 0.45, 0.50, 0.70, 1.00, 1.40]
        canon_rel_ts = [t + 0.40 for t in vad_rel_ts]
        seen_lengths = []

        class TokenRecognizer:
            def create_stream(self):
                st = types.SimpleNamespace(samples_len=0, result=None)

                def accept(_rate, samples):
                    st.samples_len = len(samples)
                    seen_lengths.append(len(samples))

                st.accept_waveform = accept
                return st

            def decode_stream(self, stream):
                # Canonical [B-1s, B+1s) slice is 2.0s (starts at 14.0s); VAD segment is 1.6s (starts at 14.4s).
                ts = canon_rel_ts if stream.samples_len == 2 * worker.RATE else vad_rel_ts
                stream.result = types.SimpleNamespace(
                    text="Welcome to our podcast.",
                    tokens=tokens,
                    timestamps=ts,
                )

        np = types.SimpleNamespace(pad=lambda samples, padding: list(samples))
        pcm_16s = struct.pack("<f", 0.2) * (16 * worker.RATE)
        pcm_17s = struct.pack("<f", 0.2) * (17 * worker.RATE)

        # Window 0: [0, 16s), clip=[0, 15000); utterance starts at 14.4s (chunk-local 14.4s).
        ev0 = []
        worker.run_file(
            io.BytesIO(pcm_16s), SpanVad(14.4, 1.6), TokenRecognizer(),
            lambda kind, **fields: ev0.append((kind, fields)), np,
            announce=False, max_segment_secs=8, allow_split=True,
            clip_start_ms=0, clip_end_ms=15000,
        )
        # Window 1: [14s, 31s), clip=[1000, 16000); utterance starts at 14.4s (chunk-local 0.4s).
        ev1 = []
        worker.run_file(
            io.BytesIO(pcm_17s), SpanVad(0.4, 1.6), TokenRecognizer(),
            lambda kind, **fields: ev1.append((kind, fields)), np,
            announce=False, max_segment_secs=8, allow_split=True,
            clip_start_ms=1000, clip_end_ms=16000,
        )

        # Full 1.6s context PCM + 2.0s shared canonical boundary slice decoded in both windows.
        self.assertEqual(
            seen_lengths,
            [int(1.6 * worker.RATE), 2 * worker.RATE, int(1.6 * worker.RATE), 2 * worker.RATE],
        )
        segs0 = [f for k, f in ev0 if k == "segment"]
        segs1 = [f for k, f in ev1 if k == "segment"]
        self.assertEqual([s["text"] for s in segs0], ["Welcome to"])
        self.assertEqual([s["text"] for s in segs1], ["our podcast."])
        self.assertTrue(0 <= segs0[0]["start_ms"] < segs0[0]["end_ms"] <= 15000)
        self.assertTrue(1000 <= segs1[0]["start_ms"] < segs1[0]["end_ms"] <= 16000)

    def test_clip_tokens_keeps_boundary_subwords_whole_and_falls_back_when_timestamps_unreliable(self):
        # Word "Welcome" crosses 15000ms: We@14850, l@14920, com@14980, e@15040.
        # Last speech token of "Welcome" is at 15040 >= 15000 -> entire word owned by W1, never split.
        toks = ["We", "l", "com", "e", " home", "."]
        ts = [0.05, 0.12, 0.18, 0.24, 0.50, 0.70]
        w0 = worker.clip_tokens_to_window(
            14800, 15800, "Welcome home.", toks, ts, 0, 15000
        )
        w1 = worker.clip_tokens_to_window(
            14800, 15800, "Welcome home.", toks, ts, 15000, 30000
        )
        self.assertIsNone(w0)
        self.assertIsNotNone(w1)
        self.assertEqual(w1[2], "Welcome home.")

        # Unreliable timestamps (missing) fall back to intact midpoint ownership.
        fb_own = worker.clip_tokens_to_window(
            14200, 15400, "Intact fallback.", None, None, 0, 15000
        )
        fb_other = worker.clip_tokens_to_window(
            14200, 15400, "Intact fallback.", None, None, 15000, 30000
        )
        self.assertEqual(fb_own[:3], (14200, 15400, "Intact fallback."))
        self.assertIsNone(fb_other)

    def test_shared_boundary_resolver_handles_bidirectional_jitter_repeats_and_chinese(self):
        # 1) Bidirectional ±60–150ms jitter on "Welcome to our podcast." across 15000ms:
        #    Left window has Welcome ending at 15066ms (>15000), right window at 14946ms (<15000)
        #    (which previously double-dropped Welcome), and reverse jitter (14900ms vs 15090ms).
        toks = ["We", "l", "com", "e", " to", " our", " podcast", "."]
        # Canonical [14000, 16000) decides Welcome -> left (<15000), "to our podcast." -> right (>=15000).
        canon_extracted = worker._extract_word_spans(
            14000, 16000, "Welcome to our podcast.", toks,
            [0.45, 0.55, 0.70, 0.92, 1.05, 1.25, 1.55, 1.85],
        )
        _, canon_words = canon_extracted
        canon = ([w for w in canon_words if w[3] < 15000], [w for w in canon_words if w[3] >= 15000])

        for (w0_delta, w1_delta) in [(+146, -110), (-120, +130), (+66, -54)]:
            base = [0.45, 0.55, 0.70, 0.92, 1.05, 1.25, 1.55, 1.85]
            ts0 = [max(0.0, t + w0_delta / 1000.0) for t in base]
            ts1 = [max(0.0, t + w1_delta / 1000.0) for t in base]
            left = worker.clip_tokens_to_window(
                14000, 16200, "Welcome to our podcast.", toks, ts0, 0, 15000,
                boundary_resolver=lambda _b: canon, total_ms=16000,
            )
            right = worker.clip_tokens_to_window(
                14000, 16200, "Welcome to our podcast.", toks, ts1, 15000, 30000,
                boundary_resolver=lambda _b: canon, total_ms=31000,
            )
            joined = " ".join(p[2] for p in (left, right) if p is not None)
            self.assertEqual(joined, "Welcome to our podcast.", f"deltas=({w0_delta},{w1_delta})")
            if left is not None:
                self.assertTrue(0 <= left[0] < left[1] <= 15000)
            if right is not None:
                self.assertTrue(15000 <= right[0] < right[1] <= 30000)

        # 2) Legitimate repeated words ("yes yes yes yes") must NEVER be deduplicated away.
        rep_toks = ["yes", " yes", " yes", " yes"]
        rep_ts = [0.50, 0.85, 1.15, 1.50]
        _, rep_canon_words = worker._extract_word_spans(
            14000, 16000, "yes yes yes yes", rep_toks, rep_ts
        )
        rep_canon = (
            [w for w in rep_canon_words if w[3] < 15000],
            [w for w in rep_canon_words if w[3] >= 15000],
        )
        rep_left = worker.clip_tokens_to_window(
            14000, 16000, "yes yes yes yes", rep_toks,
            [t + 0.12 for t in rep_ts], 0, 15000,
            boundary_resolver=lambda _b: rep_canon, total_ms=16000,
        )
        rep_right = worker.clip_tokens_to_window(
            14000, 16000, "yes yes yes yes", rep_toks,
            [max(0.0, t - 0.12) for t in rep_ts], 15000, 30000,
            boundary_resolver=lambda _b: rep_canon, total_ms=31000,
        )
        self.assertEqual(f"{rep_left[2]} {rep_right[2]}", "yes yes yes yes")

        # 3) Chinese CJK characters across 15s boundary with ±120ms jitter stay intact without drop/dup.
        zh_toks = list("欢迎收听我们的播客。")
        zh_ts = [0.40, 0.55, 0.70, 0.85, 1.02, 1.18, 1.32, 1.48, 1.65, 1.75]
        _, zh_canon_words = worker._extract_word_spans(
            14000, 16000, "欢迎收听我们的播客。", zh_toks, zh_ts
        )
        zh_canon = (
            [w for w in zh_canon_words if w[3] < 15000],
            [w for w in zh_canon_words if w[3] >= 15000],
        )
        zh_left = worker.clip_tokens_to_window(
            14000, 16000, "欢迎收听我们的播客。", zh_toks,
            [t + 0.12 for t in zh_ts], 0, 15000,
            boundary_resolver=lambda _b: zh_canon, total_ms=16000,
        )
        zh_right = worker.clip_tokens_to_window(
            14000, 16000, "欢迎收听我们的播客。", zh_toks,
            [max(0.0, t - 0.12) for t in zh_ts], 15000, 30000,
            boundary_resolver=lambda _b: zh_canon, total_ms=31000,
        )
        self.assertEqual(f"{zh_left[2]}{zh_right[2]}", "欢迎收听我们的播客。")

    def test_repeated_words_share_one_cut_when_canonical_count_differs(self):
        for times in ([14760, 15120], [14580, 14820, 15060, 15300]):
            with self.subTest(canonical_count=len(times)):
                words = [(i, i + 1, t, t, "go") for i, t in enumerate(times)]

                def resolve(boundary):
                    return ([w for w in words if w[3] < boundary],
                            [w for w in words if w[3] >= boundary])

                def clip(start):
                    return worker.clip_tokens_to_window(
                        14000, 16000, "go go go", ["go", " go", " go"],
                        [0.76, 1.0, 1.24], start, start + 15000,
                        boundary_resolver=resolve, total_ms=31000,
                    )

                self.assertEqual(f"{clip(0)[2]} {clip(15000)[2]}", "go go go")

    def test_single_sided_and_low_evidence_canonical_boundary_alignment(self):
        # 1) canon_left empty while speech starts well before B (long-1500 pattern):
        # must anchor on canon_right rather than discarding [B-1s, B).
        left_toks = ["Good", " morning", " everyone", ",", " welcome", " to", " our", " podcast", "."]
        left_ts = [0.06, 0.30, 0.66, 0.96, 1.20, 1.56, 1.74, 1.98, 2.22]  # base 13734ms
        right_toks = ["Everyone", ",", " welcome", " to", " our", " podcast", " today", "."]
        right_ts = [0.18, 0.54, 0.72, 1.14, 1.32, 1.62, 2.40, 2.60]  # base 14198ms
        canon_right = [
            (0, 1, 14960, 15020, "welcomel"),
            (1, 2, 15320, 15320, "to"),
            (2, 3, 15440, 15440, "our"),
            (3, 4, 15680, 15680, "podcast"),
        ]
        canon = ([], canon_right)
        left = worker.clip_tokens_to_window(
            13734, 16000, "Good morning everyone, welcome to our podcast.",
            left_toks, left_ts, 0, 15000,
            boundary_resolver=lambda _b: canon, total_ms=16000,
        )
        right = worker.clip_tokens_to_window(
            14198, 17000, "Everyone, welcome to our podcast today.",
            right_toks, right_ts, 15000, 30000,
            boundary_resolver=lambda _b: canon, total_ms=31000,
        )
        self.assertEqual(left[2], "Good morning everyone,")
        self.assertEqual(right[2], "welcome to our podcast today.")

        # 2) Symmetric canon_right empty while speech continues past B:
        # must anchor on canon_left rather than discarding [B, B+1s).
        canon_left_only = (
            [
                (0, 1, 14380, 14380, "everyone"),
                (1, 2, 14920, 14920, "welcome"),
            ],
            [],
        )
        sym_left = worker.clip_tokens_to_window(
            13734, 16000, "Good morning everyone, welcome to our podcast.",
            left_toks, left_ts, 0, 15000,
            boundary_resolver=lambda _b: canon_left_only, total_ms=16000,
        )
        sym_right = worker.clip_tokens_to_window(
            14198, 17000, "Everyone, welcome to our podcast today.",
            right_toks, right_ts, 15000, 30000,
            boundary_resolver=lambda _b: canon_left_only, total_ms=31000,
        )
        self.assertEqual(sym_left[2], "Good morning everyone, welcome")
        self.assertEqual(sym_right[2], "to our podcast today.")

        # 3) Repeated words with single-sided canonical anchor + bidirectional jitter.
        rep_toks = ["go", " go", " go", " go"]
        rep_base = [0.20, 0.60, 1.05, 1.45]  # base 14000ms -> 14200, 14600, 15050, 15450
        for canon_rep in [
            ([], [(0, 1, 15050, 15050, "go"), (1, 2, 15450, 15450, "go")]),
            ([(0, 1, 14200, 14200, "go"), (1, 2, 14600, 14600, "go")], []),
        ]:
            r_left = worker.clip_tokens_to_window(
                14000, 16000, "go go go go", rep_toks,
                [t + 0.08 for t in rep_base], 0, 15000,
                boundary_resolver=lambda _b: canon_rep, total_ms=16000,
            )
            r_right = worker.clip_tokens_to_window(
                14000, 16000, "go go go go", rep_toks,
                [max(0.0, t - 0.08) for t in rep_base], 15000, 30000,
                boundary_resolver=lambda _b: canon_rep, total_ms=31000,
            )
            self.assertEqual(f"{r_left[2]} {r_right[2]}", "go go go go")

        # 4) Insufficient / unmatchable canonical evidence falls back conservatively to boundary_ms
        # instead of discarding a full second of speech.
        for bad_canon in [
            ([], [(0, 1, 15100, 15100, "zzz"), (1, 2, 15400, 15400, "qqq")]),
            ([(0, 1, 14800, 14800, "zzz")], []),
            ([(0, 1, 14800, 14800, "zzz")], [(1, 2, 15200, 15200, "qqq")]),
        ]:
            fb_left = worker.clip_tokens_to_window(
                13734, 16000, "Good morning everyone, welcome to our podcast.",
                left_toks, left_ts, 0, 15000,
                boundary_resolver=lambda _b: bad_canon, total_ms=16000,
            )
            fb_right = worker.clip_tokens_to_window(
                14198, 17000, "Everyone, welcome to our podcast today.",
                right_toks, right_ts, 15000, 30000,
                boundary_resolver=lambda _b: bad_canon, total_ms=31000,
            )
            self.assertEqual(fb_left[2], "Good morning everyone, welcome")
            self.assertEqual(fb_right[2], "to our podcast today.")


if __name__ == "__main__":
    unittest.main()
