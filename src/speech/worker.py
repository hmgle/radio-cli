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

RATE = 16000
WINDOW = 512
FRAME_HEADER = struct.Struct("<QI")
MAX_FRAMED_SAMPLES = RATE

# Both presets share the SenseVoice graph, inputs, and vocabulary.
SENSE_VOICE = frozenset({"sensevoice-small-int8", "sensevoice-small-yue-int8"})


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


def run_file(source, vad, recognizer, emit, np, announce=True):
    """Backpressure retains every sample, independent of wall clock or speed."""
    def drain():
        while not vad.empty():
            item = vad.front
            samples = item.samples.copy()
            start = item.start
            vad.pop()
            # VAD may include a short tail beyond max_speech_duration.
            for cut in range(0, len(samples), 20 * RATE):
                chunk = samples[cut:cut + 20 * RATE]
                emit("decoding")
                stream = recognizer.create_stream()
                stream.accept_waveform(RATE, chunk)
                recognizer.decode_stream(stream)
                text = stream.result.text.strip()
                if text:
                    start_ms = (start + cut) * 1000 // RATE
                    end_ms = max(start_ms + 1, (start + cut + len(chunk)) * 1000 // RATE)
                    emit("segment", start_ms=start_ms,
                         end_ms=end_ms,
                         text=text, lag_ms=0)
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
        vad.accept_waveform(np.pad(samples, (0, WINDOW - len(samples))))
        drain()
    vad.flush()
    drain()
    emit("done")


def run_chunks(source, vad, recognizer, emit, np):
    """Keep the model warm across bounded, independently seekable PCM windows."""
    emit("ready")
    for line in source:
        if len(line) > 16384:
            raise ValueError("invalid chunk request")
        request = json.loads(line)
        path = request["path"]
        if os.path.getsize(path) > 32 * RATE * 4 + 2048:
            raise ValueError("oversized PCM chunk")
        vad.reset()
        with open(path, "rb") as audio:
            run_file(audio, vad, recognizer, emit, np, announce=False)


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

    model = args["model_dir"]
    common = dict(num_threads=args["threads"], provider="cpu")
    if args["model"] in SENSE_VOICE:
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

    config = sherpa.VadModelConfig()
    config.silero_vad.model = args["vad"]
    config.silero_vad.threshold = 0.5
    config.silero_vad.min_silence_duration = 0.5
    config.silero_vad.min_speech_duration = 0.25
    config.silero_vad.max_speech_duration = args["max_segment_secs"]
    config.silero_vad.window_size = WINDOW
    config.sample_rate = RATE
    config.num_threads = 1
    vad = sherpa.VoiceActivityDetector(config, buffer_size_in_seconds=40)
    if args.get("chunks", False):
        run_chunks(sys.stdin.buffer, vad, recognizer, emit, np)
        return
    if args.get("offline", False):
        run_file(sys.stdin.buffer, vad, recognizer, emit, np)
        return
    framed = bool(args.get("framed", False))
    max_lag_ms = max(30000, int(args.get("max_lag_ms", 30000)))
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
        end = start + len(samples)
        if framed:
            if framed_lag_ms(end, latest_sample[0]) > max_lag_ms:
                emit("gap")
                continue
        elif stale(end, origin[0], time.monotonic()):
            emit("gap")
            continue
        emit("decoding")
        stream = recognizer.create_stream()
        stream.accept_waveform(RATE, samples)
        recognizer.decode_stream(stream)
        text = stream.result.text.strip()
        if framed:
            lag = framed_lag_ms(end, latest_sample[0])
        else:
            lag = max(0, int((time.monotonic() - origin[0] - end / RATE) * 1000))
        if text and lag <= max_lag_ms:
            emit("segment", start_ms=start * 1000 // RATE,
                 end_ms=end * 1000 // RATE, text=text, lag_ms=lag)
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
