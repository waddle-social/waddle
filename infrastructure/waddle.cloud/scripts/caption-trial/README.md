# Streaming captions trial

The deployment target is an AMD Ryzen PRO 3600 with 32 GB of RAM and two
1.02 TB NVMe drives. The entire worker has a hard limit of 4,000,000,000
bytes, including all speaker streams. No swap, recordings or transcripts.

## Decision criteria set before measuring

For English, require p95 first nonempty partial within 1.5 s of speech
onset, p95 final within 1.0 s of end of speech, no missing partials,
word error rate at most 20% and peak memory within the cap. Measure
recognition at the worker output. End-to-end display timing is a separate
gate requiring a real client and the delivery path. A call in the stress
test has two overlapping speakers, each with an independent recognizer
stream. Test one, two, four and eight calls. Keep deployment capacity
undecided until measured on the target. Never infer it from CPU frequency.

## Repeat the test

The two candidates run locally on CPU and expose streaming revisions.
[Vosk](https://github.com/alphacep/vosk-api) with [small US English
0.15](https://alphacephei.com/vosk/models) and [sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx)
with [streaming Zipformer English](https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/tree/main)
publish Apache 2.0 licenses for the engines and selected weights.
Hosted APIs would send audio outside the worker. Batch-only models
require extra buffering and revision logic to support partial captions.

Use an isolated Python 3.11 environment. On Linux use the available
Vosk 0.3.45 wheel if the macOS pilot version is unavailable, and record
the version with the result. The commands below prepare only the test
tools and model weights, outside the repository.

```sh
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
shasum -a 256 -c "$trial/models.sha256" && unzip -q vosk.zip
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
      -p MemoryMax=4000000000 -p MemorySwapMax=0 -p LimitCORE=0 \
      -p NoNewPrivileges=yes -p ProtectSystem=strict -p RestrictAddressFamilies=AF_UNIX \
      "$work/env/bin/python" -B "$trial/trial.py" "$engine" "$work" "$calls"
  done
done
```

The pilot used Vosk 0.3.41 and the macOS sandbox below in place of systemd.
Peak RSS is an observation on macOS. Only the Linux service enforces the
hard memory limit. The worker must fit model weights, interpreter, delivery,
buffers and all active streams together inside the same cgroup.

```sh
sandbox-exec -p '(version 1)(allow default)(deny file-write*)(deny network*)' \
  "$work/env/bin/python" -B trial.py vosk "$work" 1
```

The harness synthesizes eight fixed English phrases with two eSpeak NG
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
single language fixed for the call. Feed ordered PCM frames with monotonic
capture times. Emit a segment ID, revision number, partial or final status,
capture interval and replacement text to the authenticated XMPP delivery
worker. A revision replaces the same speaker's prior partial. End of speech
flushes a final segment. On cancellation, discard buffered samples and
hypotheses. Bound the number of streams per worker and refuse additional
calls before exceeding its tested capacity.

## Local pilot, 14 December 2026

Hold deployment. Vosk is the first candidate to retest on Ryzen. It met
the pilot criteria for one two-speaker call. Zipformer missed the accuracy
target on this synthetic corpus at every load. These results come from
an Apple M1 Pro with 32 GB RAM during concurrent builds. The eight short
phrases do not represent different accents, room noise or a live meeting.
A single pass is insufficient for a production sizing decision.

| Engine | Calls | Partial p95 (s) | Final p95 (s) | Word error | Peak RSS (MB) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Vosk | 1 | 1.12 | 0.71 | 6.5% | 225 |
| Vosk | 2 | 1.64 | 1.62 | 6.5% | 291 |
| Vosk | 4 | 3.03 | 5.36 | 6.0% | 423 |
| Vosk | 8 | 6.64 | 9.42 | 5.7% | 635 |
| Zipformer | 1 | 1.56 | 0.70 | 69.6% | 280 |
| Zipformer | 2 | 1.55 | 0.70 | 69.6% | 285 |
| Zipformer | 4 | 1.60 | 0.72 | 69.6% | 324 |
| Zipformer | 8 | 1.69 | 0.97 | 69.6% | 326 |

Both engines completed all runs with file writes and network access
denied. Output contained only aggregate measurements. Host swap and
end-to-end latency were not measured. The two drives are irrelevant to
stream capacity because the worker keeps speech in memory.

For the shared SFU and tenant deployments, keep captions off with
`maxConcurrentCaptionedCalls=0` until a representative test passes.
No deployment defaults have been changed. Before enabling, repeat runs
on the intended host under the hard limit with the full delivery worker,
including a sustained worst-case speaker count and a larger test corpus.
Choose the highest tested load that consistently meets the criteria with
headroom for the SFU. If a single call misses, keep captions disabled and
retest with a different model or dedicated compute.
