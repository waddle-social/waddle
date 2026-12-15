"""In-memory, synthetic speaker streams. Only aggregate measurements leave the process."""

import argparse
import ctypes as c
import json
import math
import os
from pathlib import Path
import resource
import sys
import time

RATE = 16000
FRAME = RATE // 10
LIMIT = 4_000_000_000
SENTENCES = (
    "can you hear me now",
    "please share your screen",
    "the meeting starts at noon",
    "we should talk about the project",
    "we can meet again on monday",
    "could you repeat the last question",
    "thank you for joining the call",
    "the next train will leave in ten minutes",
    "what time is the next meeting",
    "the office is closed today",
    "i will send the link after lunch",
    "do you have any questions",
    "the first test passed yesterday",
    "my microphone was turned off",
    "please send a copy to everyone",
    "how long does it take",
    "we have three more items to discuss",
    "that is a good idea",
    "let us try a different approach",
    "i can hear you clearly now",
)


def word_errors(reference, text):
    words = text.lower().split()
    previous = list(range(len(words) + 1))
    for i, expected in enumerate(reference.lower().split(), 1):
        current = [i]
        for j, actual in enumerate(words, 1):
            current.append(min(previous[j] + 1, current[-1] + 1,
                               previous[j - 1] + (actual != expected)))
        previous = current
    return previous[-1]


def summarize(samples, peak):
    def p95(values):
        return sorted(values)[math.ceil(0.95 * len(values)) - 1]

    partials = [p for p, *_ in samples if p is not None]
    partial = p95(partials) if partials else None
    finals = [s[1] for s in samples if s[1] is not None]
    final = p95(finals) if finals else None
    wer = sum(s[2] for s in samples) / sum(s[3] for s in samples)
    return {
        "segments": len(samples),
        "partial_s": partial,
        "final_s": final,
        "wer": wer,
        "missing_partials": len(samples) - len(partials),
        "missing_finals": len(samples) - len(finals),
        "peak_bytes": peak,
        "pass": (
            len(partials) == len(finals) == len(samples)
            and partial <= 1.5 and final <= 1 and wer <= 0.2 and peak <= LIMIT
        ),
    }


def summarize_passes(passes, peak):
    # A slow repeat must not disappear into the tail of a larger sample.
    runs = [summarize(samples, peak) for samples in passes]

    def worst(metric):
        return max((run[metric] for run in runs if run[metric] is not None), default=None)

    return {
        "passes": len(runs),
        "segments": sum(run["segments"] for run in runs),
        "partial_s": worst("partial_s"),
        "final_s": worst("final_s"),
        "wer": worst("wer"),
        "missing_partials": sum(run["missing_partials"] for run in runs),
        "missing_finals": sum(run["missing_finals"] for run in runs),
        "peak_bytes": peak,
        "pass": all(run["pass"] for run in runs),
    }


def synthesize():
    import espeakng_loader
    import numpy as np

    lib = espeakng_loader.load_library()
    rate = lib.espeak_Initialize(2, 0, os.fsencode(espeakng_loader.get_data_path()), 0)
    if rate <= 0:
        raise RuntimeError("speech generator unavailable")
    buffers = []

    @c.CFUNCTYPE(c.c_int, c.c_void_p, c.c_int, c.c_void_p)
    def collect(samples, count, events):
        if samples and count:
            buffers.append(c.string_at(samples, count * 2))
        return 0

    lib.espeak_SetSynthCallback(collect)
    clips = []
    for i, line in enumerate(SENTENCES):
        if lib.espeak_SetVoiceByName([b"en-us", b"en"][i % 2]):
            raise RuntimeError("voice missing")
        buffers.clear()
        if lib.espeak_Synth(line.encode(), c.c_size_t(len(line) + 1), 0, 1, 0, 1, None, None):
            raise RuntimeError("synthesis failed")
        samples = np.frombuffer(b"".join(buffers), dtype="<i2")
        speech = np.flatnonzero(np.abs(samples) > 100)
        samples = samples[speech[0]:speech[-1] + 1]
        clips.append(np.interp(np.arange(0, len(samples), rate / RATE),
                               np.arange(len(samples)), samples).astype("<i2"))
    lib.espeak_Terminate()
    return clips


def load_engine(name, root):
    if name == "vosk":
        import vosk
        vosk.SetLogLevel(-1)
        model = vosk.Model(str(root / "vosk-model-small-en-us-0.15"))

        def stream():
            recognizer = vosk.KaldiRecognizer(model, RATE)
            completed = []

            def feed(frame, final):
                if recognizer.AcceptWaveform(frame.tobytes()):
                    completed.append(json.loads(recognizer.Result())["text"])
                result = (json.loads(recognizer.FinalResult())["text"] if final else
                          json.loads(recognizer.PartialResult())["partial"])
                return " ".join([*completed, result]).strip()
            return feed
    else:
        import sherpa_onnx
        folder = root / "zipformer"
        paths = {part: str(folder / f"{part}-epoch-99-avg-1-chunk-16-left-64.int8.onnx")
                 for part in ("encoder", "decoder", "joiner")}
        model = sherpa_onnx.OnlineRecognizer.from_transducer(
            tokens=str(folder / "tokens.txt"), num_threads=1, **paths)

        def stream():
            session = model.create_stream()

            def feed(frame, final):
                session.accept_waveform(RATE, frame.astype("float32") / 32768)
                if final:
                    session.input_finished()
                while model.is_ready(session):
                    model.decode_stream(session)
                return model.get_result(session).strip()
            return feed
    return stream


def measure(engine, calls, clips):
    import numpy as np

    rows = []
    for offset in range(0, len(clips), 2):
        # One event loop per worker, one recognizer state per speaker.
        jobs = []
        for index in range(2 * calls):
            i = offset + index % 2
            clip = clips[i]
            # Include 600 ms of endpoint silence in final latency.
            jobs.append((engine(), np.pad(clip, (0, 6 * FRAME)), len(clip), SENTENCES[i]))
        first = [None] * len(jobs)
        start = time.monotonic()
        for pos in range(0, max(len(job[1]) for job in jobs), FRAME):
            due = start + (pos + FRAME) / RATE
            time.sleep(max(0, due - time.monotonic()))
            for i, (feed, data, end, reference) in enumerate(jobs):
                if pos >= len(data):
                    continue
                last = pos + FRAME >= len(data)
                text = feed(data[pos:pos + FRAME], last)
                elapsed = time.monotonic() - start
                if last:
                    rows.append((first[i], elapsed - end / RATE if text else None,
                                 word_errors(reference, text), len(reference.split())))
                elif text and first[i] is None:
                    first[i] = elapsed
    return rows


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("engine", choices=("vosk", "zipformer"))
    parser.add_argument("models", type=Path)
    parser.add_argument("calls", type=int, choices=(1, 2, 4, 8))
    parser.add_argument("--passes", type=int, default=2)
    args = parser.parse_args()
    if args.passes < 1:
        parser.error("--passes must be positive")
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    clips = synthesize()
    engine = load_engine(args.engine, args.models)
    results = [measure(engine, args.calls, clips) for _ in range(args.passes)]
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    if sys.platform != "darwin":
        peak *= 1024
    print(json.dumps(dict(engine=args.engine, calls=args.calls, **summarize_passes(results, peak))))
