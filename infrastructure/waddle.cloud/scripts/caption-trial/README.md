# Streaming captions trial

[Results and deployment decision](../../../../docs/research/livekit-caption-trial.md)
for [#3344](https://github.com/waddle-social/waddle/issues/3344).

The deployment target is an AMD Ryzen PRO 3600 with 32 GB of RAM and two
1.02 TB NVMe drives. The entire worker has a hard limit of 4,000,000,000
bytes, including all speaker streams. No swap, recordings or transcripts.

## Decision criteria set before measuring

For English, require p95 first nonempty partial within 1.5 s of speech
onset, p95 final within 1.0 s of end of speech, no missing partials or finals,
word error rate at most 20% and peak memory within the cap. Measure
recognition at the worker output. End-to-end display timing is a separate
gate requiring a real client and the delivery path. A call in the stress
test has two overlapping speakers, each with an independent recognizer
stream. Test one, two, four and eight calls. Keep deployment capacity
undecided until measured on the target. Never infer it from CPU frequency.

## Repeat the test

Use an isolated Python 3.11 environment. On Linux use the available
Vosk 0.3.45 wheel if the macOS pilot version is unavailable, and record
the version with the result. The commands below prepare only the test
tools and model weights, outside the repository.

```sh
set -e
trial="$PWD"
work="$(mktemp -d)"
cd "$work"
python3.11 -m venv env
env/bin/pip install 'numpy==2.4.6' 'sherpa-onnx==2.0.4' 'espeakng-loader==0.2.4' 'vosk>=0.3.41,<=0.3.45'
curl -fLsS https://alphacephei.com/vosk/models/vosk-model-small-en-us-0.15.zip -o vosk.zip
mkdir zipformer
for f in tokens.txt {encoder,decoder,joiner}-epoch-99-avg-1-chunk-16-left-64.int8.onnx; do
  curl -fLsS "https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/resolve/main/$f" -o "zipformer/$f"
done
shasum -a 256 -c "$trial/models.sha256"
unzip -q vosk.zip
cd "$trial"
"$work/env/bin/python" -B -m unittest
```

Use a quiet, isolated Linux machine with cgroup v2 and systemd user
services. Check that the service manager enforces the limits. A killed
or incomplete run fails. Do not benchmark on a busy shared SFU.

```sh
for engine in vosk zipformer; do
  for calls in 1 2 4 8; do
    systemd-run --user --wait --pipe --collect \
      -E OMP_NUM_THREADS=1 -E OPENBLAS_NUM_THREADS=1 \
      -p MemoryMax=4000000000 -p MemorySwapMax=0 -p LimitCORE=0 \
      -p NoNewPrivileges=yes -p ProtectSystem=strict -p RestrictAddressFamilies=AF_UNIX \
      "$work/env/bin/python" -B "$trial/trial.py" "$engine" "$work" "$calls" --passes 2 || exit 1
  done
done
```

The pilot used Vosk 0.3.41 and the macOS sandbox in place of systemd.
For future repeats, limit native math libraries to one thread as shown below.
Peak RSS is an observation on macOS. Only the Linux service enforces the
hard memory limit. The worker must fit model weights, interpreter, delivery,
buffers and all active streams together inside the same cgroup.

```sh
export OMP_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 VECLIB_MAXIMUM_THREADS=1
sandbox-exec -p '(version 1)(allow default)(deny file-write*)(deny network*)' \
  "$work/env/bin/python" -B trial.py vosk "$work" 1 --passes 2
```

Each load starts a fresh process. The default is two passes over 20 English
phrases (114 reference words) per call. Keep a single model loaded across
passes. Expect `20 × calls × passes` completed segments. The reported
`partial_s` and `final_s` are the worst per-pass nearest-rank p95 values
among delivered results. They are null if no such results arrived.
`wer` is the worst per-pass word error rate. Missing partials and finals
are counted across passes. Either fails the load even if the remaining
results meet every target. Each JSON `pass` describes only recognition.
A missed performance target still returns a JSON result so the sweep can
continue. A failed process or a missing result invalidates the sweep.

The harness synthesizes the fixed English phrases with two eSpeak NG
voices in memory and trims leading and trailing silence. One event loop
feeds each speaker 100 ms chunks of 16 kHz mono PCM at wall-clock pace.
Each call repeats the same pair of phrases concurrently. Final delay
includes 600 ms of endpoint silence, decoder backlog and finalization.
The word error rate counts insertions, deletions and substitutions across
the corpus. Only aggregate numbers go to stdout. Never provide call audio
or log recognizer hypotheses. Check stderr and require zero file writes
and no external network access while decoding.

## Worker contract

Open one stream per (call, participant, track generation, language) with a
single language fixed for the call. Feed ordered 16 kHz mono PCM frames
(signed 16-bit little endian) with monotonic capture times. Emit a
segment ID, revision number, partial or final status,
capture interval and replacement text to the authenticated XMPP delivery
worker. A revision replaces the same speaker's prior partial. End of speech
flushes a final segment. On cancellation, discard buffered samples and
hypotheses. Bound the number of streams per worker and refuse additional
calls before exceeding its tested capacity.
