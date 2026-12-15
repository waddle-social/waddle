# Live captions trial, 14 December 2026

**Hold deployment.** Neither candidate has demonstrated acceptable
speech-to-screen latency on the intended EU host. Test Vosk first when
a quiet AMD Ryzen PRO 3600 is available. Keep the worker disabled and
use a provisional `maxConcurrentCaptionedCalls` of `0` on the shared SFU.
The [current deployment default](../operations/tenant-calls.md) remains
`none` (no cap). No infrastructure or tenant configuration changed.

## What we measured

The [trial runner and repeat instructions](../../infrastructure/waddle.cloud/scripts/caption-trial/README.md)
use synthetic English speech only. For a call, two speakers talk at once
on separate streams. Before the pilot, we set the following limits for
each load.

| Measurement | Required result |
| --- | --- |
| First nonempty partial from speech onset | p95 ≤ 1.5 s |
| Final from speech end, including 600 ms of endpoint silence | p95 ≤ 1.0 s |
| Word error rate | ≤ 20% |
| Memory for the entire worker, all speakers and delivery | ≤ 4,000,000,000 bytes, no swap |

The pilot required a partial for every utterance. The expanded trial
also requires a nonempty final for every utterance. Timing ends at
recognizer output. The worker, XMPP delivery, and rendering still need a
test that times the same events through the first visible client update.

Both [Vosk](https://github.com/alphacep/vosk-api) with
[small US English 0.15](https://alphacephei.com/vosk/models) and
[sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) with
[streaming Zipformer English](https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26)
offer local, CPU-based streaming with replaceable partials. Their engines
and selected weights carry Apache 2.0 licenses. Hosted speech APIs
would send audio to another operator. Batch-only decoders require a
separate streaming and revision layer.

## Original pilot

[The first harness](https://github.com/waddle-social/waddle/pull/3680)
ran a single pass of eight phrases per call on an Apple M1 Pro with
32 GB RAM during concurrent builds. Vosk met the recognition targets
at one call only. Zipformer missed the accuracy target at every load.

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

## Repeated run under contention

We expanded the corpus to 20 phrases and ran two passes of Vosk for
one call. Each pass used two different eSpeak NG voices. The machine
was the same model as in the pilot, running macOS 27.2.1, Python 3.11.18,
Vosk 0.3.41, NumPy 2.4.6 and espeakng-loader 0.2.4. Its one-minute load
average exceeded 100 on ten CPU cores during concurrent builds. The
single completed load took 185 seconds. We paused the sweep until the load fell.

| Segments | Worst partial p95 | Worst final p95 | Worst word error | Missing partials / finals | Peak RSS |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 40 | 7.00 s | 12.89 s | 19.3% | 0 / 0 | 168,361,984 bytes |

Both delays failed. The corpus, repeat count and background workload
differ from the pilot. The difference cannot establish a regression or
isolate the effect of contention.

## Expanded two-pass sweep

From 15:42 to 15:54 UTC we repeated both engines on the same Mac with
the 20-phrase corpus. We ran Zipformer (sherpa-onnx 2.0.4) then Vosk at
each load, with one thread per math library. Each row reports the worse
of the two pass results for each metric. Every one of the 1,200 segments
returned a partial and a final. No load passed all the targets.

| Engine | Calls | Segments | Partial p95 (s) | Final p95 (s) | Word error | Peak RSS (MB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Zipformer | 1 | 40 | 1.545 | 0.708 | 71.1% | 269.2 |
| Zipformer | 2 | 80 | 1.581 | 0.711 | 71.1% | 254.0 |
| Zipformer | 4 | 160 | 1.605 | 0.722 | 71.1% | 305.3 |
| Zipformer | 8 | 320 | 1.691 | 0.843 | 71.1% | 293.1 |
| Vosk | 1 | 40 | 1.546 | 0.719 | 19.3% | 204.2 |
| Vosk | 2 | 80 | 3.260 | 3.159 | 20.2% | 255.7 |
| Vosk | 4 | 160 | 4.135 | 4.368 | 19.1% | 432.4 |
| Vosk | 8 | 320 | 7.224 | 10.350 | 19.1% | 698.1 |

At one call, Vosk met the accuracy and final delay targets but missed
the partial target by 46 ms. At two calls its final delay exceeded
three seconds. Zipformer kept final delay under a second at all four
loads, but its word error rate was over three times the limit. The
machine was still doing other work. One-minute load averages at process
start ranged from 10.43 to 55.73, so the figures describe this run only.
They cannot establish a fair speed ranking or a production capacity.

The macOS sandbox denied network access and file writes during
recognition. Each of the eight processes returned only aggregate
measurements and wrote zero bytes to stderr. Peak RSS covers the
recognizer process. The Mac did not enforce the Linux cgroup or
zero-swap requirement. No call audio, transcripts or model weights
are part of this report.

## What would allow deployment

1. On a separate, quiet Ryzen PRO 3600 with 32 GB RAM, run both pinned
   engines at 1, 2, 4 and 8 two-speaker calls. Check the Linux cgroup
   enforces the 4 GB budget and zero swap. Repeat with sustained speech,
   varied accents, background noise and the maximum expected simultaneous
   speakers. Keep audio and hypotheses in memory and inspect only aggregate
   output. Discard a run with any content logged.
2. Include the complete worker and time synthetic speech through client
   display. On a shared host, confirm there is still CPU and memory
   headroom for media forwarding. If one call misses, keep the limit at
   zero and retest with dedicated compute or a different streaming model.
3. Use the highest load that repeatedly passes all limits with headroom.
   Tenant operators should repeat this on their hardware for each
   supported language and speech workload. A per-tenant quota alone
   cannot protect a shared worker from aggregate demand. Bound total
   simultaneous tracks and calls at the worker too.

The [worker contract](../../infrastructure/waddle.cloud/scripts/caption-trial/README.md#worker-contract)
keeps each participant and track generation separate. It specifies
ordered PCM input, segment revisions, finalization and cancellation.
Only English was exercised. Keep `en` provisional until a worker is
selected and validate language support when that worker is configured
([#3616](https://github.com/waddle-social/waddle/issues/3616)).
