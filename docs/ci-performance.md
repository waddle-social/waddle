# Waddle CI under 15 minutes

Prepared 20 September 2026. Source baseline: `main` at `c6169598d2426e483c1c7a2c062ca7f1aba352ac`. The initial plan is followed by the implementation and measurement record for PR #1801. Proposed timing budgets are acceptance targets, not measured speedups.

**September changed-source result:** `b321fc73` passed all 11 ordinary workflows in
**12m56s**, including queueing and cache post work. The Rust workflow took
**12m53s** and all 10,645 selected test identities passed. This is the first
successful measured trial under 15 minutes; the planned 20-run sample,
dependency/toolchain stress cases and live main-publication measurement remain
outstanding. See the final trial record below.

In the September baseline, the all-features Rust test build dominated PR feedback. The server PR workflow took 55m51s, including 34m16s compiling tests and 10m51s executing them. Rust CodeQL took 19m42s.

## Current PR and merge-queue routing

A pull request starts one GitHub-hosted smoke job. It checks the actual diff and runs
short contracts for affected projects without starting Nix, Gradle, a simulator,
or a full Cargo build. SonarCloud reports separately through its GitHub App.

The merge queue runs the affected verification lanes on the combined candidate.
Main owns Apple Swift and simulator builds, releases, deployments, and the all-features PostgreSQL publication gate. Its server publication workflow also runs the default-feature nextest suite. The queue retains that suite for fixture and CI changes that need separate candidate coverage.
The server and Apple workflows let active main verification finish while newer pending pushes coalesce.
The [integration workflow](integration-ci.md) describes the checks and their trust
boundary. The [queue policy](../infrastructure/github/README.md) describes the native
merge window and how to inspect its live settings.

## What the measurements show

Inspected the latest 50 workflow records, detailed jobs for six selected runs, logs for the main bottlenecks, current CUE/Nix/workflow configuration, and relevant existing PRs. Four recent successful source-changing server PR runs took 54m36s, 54m36s, 54m52s and 55m51s. This is a small diagnostic sample, not an established p95.

| Component | Observed duration | Interpretation |
| --- | ---: | --- |
| Latest server PR workflow | 55m51s | End-to-end workflow elapsed time |
| Time before its `nixTest` job starts | 7m53s | Includes dependency prewarm and scheduling delay |
| `nixTest` Cargo compilation | 34m16s | Largest target for improvement |
| `nixTest` execution | 10m51s | 10,645 passed; 1 skipped; 213 binaries |
| Rust CodeQL job | 19m42s | Extraction about 6m47s, finalization 1m27s, query phase about 10m48s |
| Default-feature XMPP server job | 12m55s | Compilation 4m16s, execution 5m25s, plus setup and cache work |
| Latest main server workflow | 16m36s | Includes publication; serial stages and repeated builds are opportunities |

Sources: [latest server run](https://github.com/waddle-social/waddle/actions/runs/35473755879), [test job and log](https://github.com/waddle-social/waddle/actions/runs/35473755879/job/105979513082), [previous server run](https://github.com/waddle-social/waddle/actions/runs/35470471264), [Rust CodeQL job](https://github.com/waddle-social/waddle/actions/runs/35473755880/job/105979297577), [XMPP compliance run](https://github.com/waddle-social/waddle/actions/runs/35473756169), [main run](https://github.com/waddle-social/waddle/actions/runs/35461966304).

`nixBuildDeps` ended at 22:36:56; `nixTest` started at 22:43:08, another 6m12s later. That delay is visible in job timestamps. Runner capacity or scheduling needs investigation; account quotas were not inspected, so the cause is not proven.

## 1. Establish a reproducible benchmark and preserve coverage

First implementation PR: instrument the current graph before changing its semantics.

- Record event creation, job eligibility, job start, setup/cache restore, Cargo compilation, linking, test execution, artifact transfer, cache upload and check reporting separately.
- Capture Cargo timings, peak resident memory, CPU utilization, archive bytes and nextest per-test results. The current one-job Cargo setting limits concurrent compiler processes; it does not imply that rustc uses only one CPU.
- Record the test inventory separately for default features and all features, including ignored tests, doctests, supported targets, XEP suites and release-image validation. Count equality alone is insufficient: compare test identities and feature configurations.
- Use representative server, XMPP, shared client, frontend, CI, dependency and toolchain changes. Distinguish a warm dependency cache from an exact-source result-cache hit.

The 11m52s workflow on closed, unmerged [PR #1797](https://github.com/waddle-social/waddle/pull/1797) is not proof that this optimization already exists. Its Nix test step took only 81 seconds, while the separate default-feature Cargo job built and ran a different configuration. The observed fast cached result is not comparable to the source-changing 34-minute build.

## 2. Reduce compilation before multiplying test runners

Files: `flake.nix`, `server/Cargo.toml`, `server/env.cue`, and the runner profile configuration.

The [Nix test derivation](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/flake.nix#L362-L382) explicitly sets `CARGO_BUILD_JOBS=1`: its comments document a roughly 10 GB server lib-test compiler process and OOM failures on 8 CPU / 16 GB runners. Removing this cap on the current runner would reintroduce a known failure.

Run an A/B benchmark on an isolated 16 CPU / 64 GB builder, starting with Cargo jobs 2 and 4. Choose the best measured combination of elapsed time, peak memory and cost per successful commit. Do not assume proportional scaling or set jobs to the CPU count blindly.

The [CI test profile](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/Cargo.toml#L138-L150) already has LTO off, 16 codegen units, optimization level 1 and line-table debug information. Benchmark optimization level 0 for workspace/test code while retaining optimized dependencies. Measure total build-plus-test time; reject it if slower execution eliminates the compilation savings. Keep production build profiles intact and preserve deliberate feature/profile coverage.

If compilation cannot reach the six-minute budget, use Cargo timings to choose the next structural fix. There are 92 top-level server integration-test roots and 93 XMPP roots. Consolidating related roots into a measured number of domain harnesses can reduce repeated linking, but is contingent on linking being material. Preserve dedicated named XEP test modules, fixture discovery and test identities. Update all nextest binary filters, test groups and machine reservations together. Avoid one giant replacement harness that creates another memory bottleneck. If the server lib-test remains dominant, split its test-heavy domains along real crate boundaries.

Exit condition: a representative changed-source all-features build meets the target without OOMs or reduced coverage. The current evidence does not establish that runner resizing alone can achieve this.

## 3. Compile once per configuration, then shard execution

Files: `flake.nix`, `server/env.cue`, `server/.config/nextest.toml`, and test runner scripts.

Create one immutable nextest archive for each distinct build configuration. Key reuse by package selection and the resolved feature graph, as well as source, target, profile and toolchain. Default-feature and all-features builds require separate artifacts; package-only XEP invocations with `test-utils` can require further artifacts because workspace selection can unify additional dependency features. Preserve each invocation unless equivalence is demonstrated. Fan each archive out to initially four execution shards, using recorded durations to avoid a long tail. Do not run a complete Cargo compilation in every shard. Nextest directly supports [archiving builds](https://nexte.st/docs/ci-features/archiving/) and [partitioning execution](https://nexte.st/docs/ci-features/partitioning/). Retain `cargo test --doc` separately: nextest archives do not replace the doctest gate.

Safety and correctness are part of this change:

- Give each shard a fresh PostgreSQL instance or fully isolated database. Preserve the existing serial PostgreSQL test group within a shard until its shared-table assumptions are removed.
- Preserve exclusive-machine execution for the clustering, cross-node resume and full-server scenarios. Reserve a separate execution lane where useful.
- Use the same source revision, nextest version, target, toolchain, features and profile for archive producers and consumers. Carry fixtures, helper binaries, Nix runtime closures, shared libraries and required environment. A nextest archive alone is not proof that Nix-built tests are portable.
- Fix or reproduce compile-time source paths before splitting workers. Tests such as [capability evidence](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/crates/waddle-server/tests/server_capability_manifest.rs#L37-L39) and [CUE scenarios](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/crates/waddle-server/tests/xmpp_e2e_cue.rs#L842-L849) use `env!("CARGO_MANIFEST_DIR")`, which embeds the Nix builder's source path. A source checkout or nextest path remap cannot rewrite those strings. Add runtime fixture roots or recreate the required layout, then execute the archive on another runner with a different checkout path, covering capability, scenario and infrastructure drift tests.
- Compare the union of executed test identities with the expected inventory for each configuration. Fail on missing shards, unexpected exclusions or dropped tests. Keep retries at zero.
- Measure transfer and extraction before choosing artifact shape. Large archives can consume the entire savings; split transferable artifacts by domain if measurements require it.

The current [nextest configuration](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/.config/nextest.toml) documents why database serialization and whole-machine reservations exist. Do not remove them to make the timing chart look better. The longest observed individual test was about 61 seconds; the three-and-a-half-minute shard budget remains an experiment because grouping and distribution also matter.

## 4. Reuse verified outputs and align PR with main

Files: `server/env.cue`, `flake.nix`, `ci/contributors/nix.cue`, generated workflows and cache documentation.

Make PR and main consume the same validated task definitions and preserve both default-feature and all-features coverage. Their current commands differ. Do not assume the default-feature XMPP server job covers every default-feature workspace target from main.

Build release images and WASM extensions alongside tests, then publish those exact verified outputs after checks pass. Main currently waits for validation before building extensions, and its publishing task compiles the five extensions again on another runner. The generated upload is not paired with a corresponding download in the publisher. Preserve production fat-LTO codegen and packaging verification on PRs; shipping compilation must not disappear outside the measured CI boundary. See [task selections](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/env.cue#L113-L174), [extension dependencies](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/env.cue#L444-L466) and [publication rebuild](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/server/env.cue#L937-L950).

Narrow Nix source inputs and per-job selection to actual transitive dependencies, retaining manifests, build scripts, fixtures and configuration inputs. Do this after the main bottlenecks are fixed. Hestia and FlakeHub already exist; [their documented coverage excludes ordinary Cargo target directories](https://github.com/waddle-social/waddle/blob/c6169598d2426e483c1c7a2c062ca7f1aba352ac/docs/ci-hestia-cache.md#L14-L18). Cache claims must identify exactly which outputs are reused. Preserve trusted/untrusted cache separation and bind reusable outputs to their complete inputs.

CUE remains authoritative. Regenerate workflows with `cuenv sync ci -A` and `bash scripts/sync-rust-tests.sh`, then verify both generators in drift checks. Preserve Clippy `-D warnings`, dedicated XEP coverage, and the existing CUE version pin.

The open [Dagger trial, PR #1800](https://github.com/waddle-social/waddle/pull/1800), should use the same benchmark and coverage contract. Its own plan acknowledges cold Rust builds without persistent caching. An orchestration migration is not a prerequisite for fixing the measured bottlenecks.

## Timing contract and rollout

Measure from the latest commit's CI event to completion of every applicable check, including scheduling delay, cache/transfer work and reporting. Measure main publication separately from PR checks, also targeting under 15 minutes. External provider outages must be visible, not silently discarded from the report.

| Critical test path stage | Target budget |
| --- | ---: |
| All scheduling, worker bootstrap and dependency preparation, including shard startup | 2m |
| Changed-source compilation | 6m |
| Archive transfer and extraction | 1m |
| Longest test shard | 3m30s |
| Result aggregation and reporting | 30s |
| Total working target | 13m |
| Remaining margin before 15m | 2m |

CodeQL, release-image validation, lint, doctests, XEP feature variants and applicable frontend/mobile checks run alongside this path. Their individual completion budgets must fit within the same 15 minutes. The latest native/client checks were below 15 minutes, but runner contention and shared Rust changes still belong in the validation sample.

Implementation order:

1. Instrument and baseline; benchmark compiler memory/parallelism and Rust CodeQL independently.
2. Land the measured compiler improvement. Apply harness/crate restructuring only if compilation misses budget.
3. Add immutable archives and isolated execution shards, with explicit inventory verification.
4. Align PR/main coverage and reuse image/WASM outputs; tune scheduling and cache invalidation.
5. Introduce an always-reporting aggregate CI check after parity is proven. It must fail on any selected job failure, cancellation or unexpected skip. Ensure merge-queue events run it before making it required; existing workflow-level path filters must not strand checks.

The inspected active main ruleset has merge-queue configuration but no required-status-check rule. Its grouping wait setting is ten minutes; do not confuse that configured setting with an observed delay on every merge. Verify effective enforcement when installing the aggregate gate. Actual merge-queue latency is a separate operational metric.

Initial acceptance: 20 representative changed-code runs complete all applicable checks in under 15 minutes, including default and all-feature variants, queueing, source-cache misses and artifact work. Include dependency and toolchain cache misses in explicit stress cases and report their timings separately; do not declare the universal target met if these still exceed it. Then track rolling p50/p95, cost per successful commit, peak memory, flakes and cache performance. Twenty runs are an initial acceptance sample, not statistical proof of a long-term percentile.

Stop conditions: missing coverage, new OOMs, hidden retries, incorrect cache reuse, or any prerequisite exceeding its budget. Retain the previous complete graph until replacement coverage and artifacts have been demonstrated. A 15-minute timeout alone does not deliver faster successful CI.

## Implementation pilot: PR #1801

Goal: every applicable PR check finishes within 15 minutes of the commit event,
with a 13-minute working budget. A successful cached run alone does not establish
this target. Main publication is measured separately, also against 15 minutes.

The first pilot at `6c9bd09d` kept the complete test suite in one job to measure
compiler parallelism independently. Rust CodeQL used a 16 CPU / 32 GB runner,
16 threads and 28 GB analysis memory, retaining the existing languages and query
configuration. The [CodeQL workflow](https://github.com/waddle-social/waddle/actions/runs/35501509537)
finished in **9m47s** from workflow creation; its Rust job took **8m22s**, compared
with **19m42s** in the baseline. This is one measurement, not a percentile claim.

The [Rust pilot](https://github.com/waddle-social/waddle/actions/runs/35501509477)
exposed **7m14s** of waiting between the dependency-prewarm job finishing and the
32 CPU / 64 GB test job starting. Its compilation finished in **8m34s**,
versus **34m16s** in the baseline; the measured compiler phase including nextest
setup took 516 seconds, with an 11.3 GiB largest-process RSS.
Observed Namespace overlap reached 64 vCPU;
that supports resource contention as a cause, but does not establish the account's
configured quota. The compiler now starts directly, at higher scheduling priority.
PR validation, root synchronization and the smaller XMPP lanes use GitHub runners;
the heavy XMPP server lane and four test workers use the existing
8 CPU / 16 GB profile. The new compiler's memory guard requires at least 56 GiB
available on a nominal 64 GB worker. The ordinary Nix check remains at one Cargo
job for smaller machines.

The replacement test path compiles once and assigns most whole test binaries to
four groups balanced by executable size. The server library and cluster end-to-end
binary are included in every archive so their slow, database-serialized tests can
still be partitioned across four independent databases. Each worker runs its
unique binaries, then its hash partition of the two shared binaries, reusing one
extraction. Inventory checks prove the selected tests cover the original inventory
without overlap; binary overlap is allowed only for those two explicit IDs.
Native nextest binary filters create
four separate archives without rebuilding. Each archive is a separate output
of the same Nix derivation and a separate raw GitHub artifact; a worker downloads
only its own output. Explicit runtime-library references remain in each output's
Nix closure. Each worker verifies the expected store path, imports its archive,
checks its partition's inventory, and runs with its own PostgreSQL instance and
unchanged nextest scheduling restrictions. Runtime fixture and executable paths
replace embedded builder paths in tests. Doctests and the distinct XMPP feature
configurations retain their existing jobs.

The Rust workflow is generated directly from `ci/rust-tests/workflow.cue`, which
imports the task commands from `server/env.cue` and the shared Nix/cache setup.
cuenv 0.55.0's matrix generation neither preserves ordinary dependencies nor
exposes artifact compression, and its task wrapper loads the complete development
shell. The focused generator runs the same Nix tasks directly, uploads the shard NARs without an additional ZIP layer, and was
given the pull-request path triggers until 2026-11, when it became dispatch-only
(see "Pull request scope (2026-11)"). The metadata travels separately; workers verify the
NAR checksum and expected output before importing it.
Run `bash scripts/sync-rust-tests.sh` after changing those inputs; `checkCiDrift`
checks this generator alongside cuenv. The final `nixTest` gate always reports and
requires the archive and all four workers to succeed. Merge-queue triggers remain
a prerequisite before installing it as a required status check.

Main starts release-image and WASM builds alongside validation. Publishing uses
the same Nix image and five WASM outputs after every validation gate succeeds.
FlakeHub substitution on the publication worker still needs a live main run;
a cache miss may rebuild those outputs, so no publication timing claim is made.

The superseded single-job pilot also failed the concurrent extension groupchat
PostgreSQL test's terminal-receipt assertion. Its 32-CPU runner raised nextest's
default test concurrency from 8 to 32 against one database. The archive workers
restore the baseline 8-CPU concurrency with separate databases. The failure's
cause remains unproven: source review ruled out shared-schema interference and
the response-timeout explanation. An unverified test synchronization change was
reverted. The terminal-receipt assertion, PostgreSQL grouping and production
behavior remain unchanged; retain this failure in the pilot record and investigate
missing receipts if it recurs on the 8-CPU workers.

Validation-only Nix checks no longer export Cargo target directories. Their
commands and dependency artifacts are unchanged; release, WASM, archive and shard
outputs keep their required contents. In the changed-source trial, the
XMPP server check passed all 4102 tests but then uploaded 3.3 GiB and spent 81 seconds
in Hestia/FlakeHub post-job cache work. These target exports have no downstream
consumer. Removing them preserves cached check results while avoiding that
unnecessary upload; savings still require a live comparison.

The changed-source archive trial compiled with **rustc/Cargo 1.98.1**, the latest
stable release listed by the Rust project on 20 September 2026. The repository
already pins it. A compiled probe using the same Nix compiler and GCC wrapper
confirmed LLD 22.1.8 is selected; no flag disables the faster linker. Those gains
are already in the baseline, so no Rust version bump is needed. See the
[1.98.1 announcement](https://blog.rust-lang.org/2026/09/03/Rust-1.98.1/).
The trial's compile phase took 513 seconds. The visible cgroup lifetime peak was
61.5 GiB with no OOM events; this includes cache and setup memory and is not compiler
RSS. It does not justify increasing Cargo parallelism yet.

The [archive producer](https://github.com/waddle-social/waddle/actions/runs/35502717093/job/106057270776)
waited 5m13s to start, compiled tests in 8m32s, produced a 7.18 GB compressed archive,
and spent 4m09s uploading it. The producer job took 17 minutes before workers could
start. That trial misses the target; the remaining work must reduce scheduling,
archive size/transfer and execution overhead, not count a cache hit as a solution.

One worker in that trial reported a successful artifact download but received an
incomplete file set; the other downloads took about ten minutes but eventually
completed. This matches the open upstream
[download-artifact ZIP failure](https://github.com/actions/download-artifact/issues/454).
The next trial uses the supported raw-file artifact mode with explicit SHA-256
verification. No test retries or assertions were weakened.

The archive trial measured lossless long-range Zstandard compression with a
128 MiB window. Recompression took 67.62 seconds to reduce 7,260,878,677 bytes
to 6,528,387,293 bytes, only 10.1%. Remove this extra pass: its observed cost
exceeds the expected transfer saving at the measured upload rates. Keep
nextest's native archive compression. A larger 512 MiB window was rejected
because pinned nextest cannot decode it without a different extraction path.

At David's suggestion, the compiler experiment compares the pinned Nix
`mold` 2.42.0 package against bundled LLD. A workspace-only rustc wrapper explicitly
selects Nix-wrapped mold and participates in Cargo fingerprints, retaining cached
third-party dependencies. Every archived ELF must identify the pinned mold
version, and runtime library paths are verified before transfer. Acceptance uses
the full changed-source compile
phase, the unchanged test inventories and all passing workers. Published linker
benchmarks are motivation, not Waddle measurements. The experiment keeps release
packaging and its separate validation intact.

The [mold producer](https://github.com/waddle-social/waddle/actions/runs/35504814800/job/106062722062)
compiled in 478.3 seconds versus the previous LLD trial's 512 seconds, about 7%
faster. This is one comparison, not a sustained performance claim. Cargo reports
1,134 fresh dependency units and 225 compiled units; the archive contains the
same 213 test binaries, 10,621 selected tests and one ignored test. All archived
ELF executables identify mold. Raw NAR upload took 44 seconds versus the earlier
ZIP upload's 249 seconds. The builder still took 14m21 after starting, plus its
6m20 queue wait; the complete workflow remains above target.

Cargo's timing report identifies the server library test binary at 352 seconds
and the ordinary server library at 231 seconds, including 165 seconds of code
generation. The next experiment applies named, archive-only `opt-level=0`
overrides to `waddle-server` and `waddle-xmpp`; third-party dependency settings,
release profiles, line tables and test selection remain unchanged. Acceptance
still requires complete passing tests and measured end-to-end latency.

Three workers in that first archive trial subsequently passed: shard 2 ran 2,684
tests in 91 seconds, shard 3 ran 2,630 in 135 seconds, and shard 4 ran 2,573 in
154 seconds. Extraction took 49–56 seconds. Shard 1 did not execute because its
download was incomplete, so this remains a failed run with incomplete coverage.
See [shard 2](https://github.com/waddle-social/waddle/actions/runs/35502717093/job/106059873574),
[shard 3](https://github.com/waddle-social/waddle/actions/runs/35502717093/job/106059873481),
and [shard 4](https://github.com/waddle-social/waddle/actions/runs/35502717093/job/106059873478).

The next run, at `536c6784`, again waited 6m20 for the archive builder. Move
chat's PR job to GitHub's Ubuntu runner to release another shared Namespace
slot; its main deployment runner stays unchanged. The account's actual
concurrency entitlement has not been verified, so this is a measured queue
reduction experiment rather than a guaranteed capacity fix.

That run also exposed a missing system CA bundle in the GitHub runner's Nix
test sandbox. The exact Rust certificate loader found zero roots without an
explicit bundle and 121 roots with the pinned `cacert` bundle. Set
`SSL_CERT_FILE` in the shared test environment, including shard and XMPP jobs;
certificate verification stays enabled and dependency-cache identities are
unchanged. Full CI validation of this correction is pending.

Keep the archive out of the duplicate binary-cache upload: its first upload
took another 57 seconds for 7.1 GiB after the Actions artifact had already been
published. A command-scoped post-build hook filters only the exact archive
output and delegates all dependency outputs to the existing hook. Four focused
tests and a real Nix dependency/archive build verify this behavior. Cache
restores, dependency uploads and global Nix configuration remain in place.
This filters Hestia only: FlakeHub independently watches Nix store events and
has no supported per-path exclusion in the pinned version. In the mold trial,
Hestia took 87.7 seconds and the following FlakeHub drain waited another 52
seconds for the archive. Removing one duplicate upload reduces cache pressure;
the subsequent trial must measure how much critical-path time it actually saves.

The shared 6.54 GB archive still took 9m31–9m43 to download in three raw-transfer
workers; eliminating ZIP improved upload time but did not fix download latency.
All four workers ultimately passed all 10,621 selected tests, but the workflow
completed at 11:04:58 after starting at 10:20:57: 44m01, above target.

The next revision emits four filtered archives instead of sending the entire
archive to every worker. Pure whole-binary partitioning was rejected before CI:
observed server-library PostgreSQL-group tests account for about 391 seconds of
serialized execution, and cluster end-to-end tests another 177 seconds of
whole-machine reservations. Keeping each on only one worker would undo test
parallelism. Share those two binaries and partition their tests, while placing
the remaining binaries uniquely by size. Actual test duration and transfer
balance must be measured in CI. Coverage checks include ignored and zero-test binaries, not just the count
of selected tests. The transfer manifest binds each uniquely named shard payload
to its exact Nix output before any import.

The GitHub-hosted XMPP server lane regressed from 4m13 compilation to 12m47,
after another 5m25 of input restoration. Return that lane to Namespace in a
separate CUE-generated pipeline; unit and XEP lanes stay on GitHub. Trial CodeQL
with 8 CPU / 16 GB, eight threads and 14,336 MB instead of the successful
16 CPU / 32 GB configuration. Together with moving chat's PR lane, the known
simultaneous Namespace allocation becomes 64 CPU / 128 GB. Account limits remain
unverified. CodeQL's original GitHub-hosted four-thread scan used approximately
14.6 GB, but its new eight-thread completion time is still an experiment and must
fit the full 15-minute gate without changing query coverage.

## Hybrid archive trial: `02c406d3`

The [changed-source Rust trial](https://github.com/waddle-social/waddle/actions/runs/35508451230)
finished in **16m57s**, with one failing test; the goal remains unmet. This was a
real workspace rebuild, not an archive cache hit. Compilation took **180.65s**
with the two archive-only optimization overrides, compared with 478.3s before.
The builder started nine seconds after the workflow event and finished in 6m43s.
Four archives were approximately 1.95 GB each; raw uploads took 48 seconds total.
Hestia's drain took 4.18s, with no archive outputs uploaded, and FlakeHub's post
step took 1.11s. The visible cgroup lifetime peak was 60.88 GiB with no memory
events; this is not compiler-phase RSS and does not justify more Cargo jobs.

| Worker | Archive download | Unique-binary tests | Shared-binary tests | Result |
| --- | ---: | ---: | ---: | --- |
| 1 | 3m06s | 17.222s | 261.454s | Passed |
| 2 | 2m37s | 35.991s | 84.860s | Passed |
| 3 | 2m45s | 20.976s | 112.817s | One failed test |
| 4 | 3m13s | 10.286s | 147.133s | Passed |

All 10,645 selected tests executed; 10,644 passed. The 24-test increase from the
preceding trial came from upstream commit `b341e180` entering the PR merge
checkout; exact test-identity comparison found 24 additions and zero removals.
The janitor cancellation test
raced an outer one-second deadline against an intended one-second terminal
cleanup attempt. Its correction uses paused Tokio time and checks both the
cleanup duration and cancellation bound. Chat also exposed an editor test's
dependence on a different test leaving `navigator` installed; its fixture now
owns and restores that global. Neither correction changes production behavior.

The root drift gate caught cuenv setup rewriting the lock from incomplete
project discovery. Setup must preserve runtime locks, and explicit project
checks must fail on evaluation errors. The previously green discovery-based
drift lane is insufficient evidence because cuenv 0.55 can silently omit failed
projects. Setup now synchronizes only root VCS dependencies, and the drift gate
checks each tracked project explicitly. Local generation and its consistency
check passed using a scratch-only copy of cuenv with its evaluation timeout
extended from 10 to 60 seconds. The original binary and CI's 0.55.0 pin are
unchanged; the corrected live checks with that original tool remain required.

The next trial uses nextest's native hash partitioning for the two shared
binaries. Applying the pinned algorithm to this run's measured test durations
estimates serial database/cluster work at 164/161/176/104 seconds, versus
261/85/113/147 seconds with count partitioning. These are scheduling estimates,
not measured future runtimes. Four workers keep 8 CPU / 16 GB and receive
[scheduling priority](https://namespace.so/docs/solutions/github-actions/runner-controls/job-ordering)
to reduce the delayed fourth worker. Inventory equality and complete coverage
remain mandatory.

Other observed workflows finished within 15 minutes: CodeQL 9m51s, server
validation 8m24s, XMPP server compliance 11m18s, smaller XMPP checks 5m46s,
Android PR 10m45s, Android device checks 7m30s and Apple 3m27s. Root sync and chat
failed, so these timings do not establish an all-green result. Measurements run
from workflow creation to last job completion; event delivery and later check
reporting are not included.

[Reference-project review](ci-reference-projects.md) separates Deno/Warp's Cargo
artifact caching from Union's source-scoped package builds. The
cache qualification (removed with the FlakeHub comparison harness; see git history) tested existing services on identical
outputs without allowing compilation. Provider qualification ran after ordinary
CI and was experimental measurement, not a new required production gate or proof
of changed-code latency. The archive itself is included to test whether direct
Nix substitution can improve the remaining Actions download bottleneck.

## First fully green changed-source trial: `f7525e51`

The [Rust workflow](https://github.com/waddle-social/waddle/actions/runs/35510413164)
passed all 10,645 selected tests and exact inventory checks in **16m26s**.
All other ordinary workflows were green; the slowest was XMPP server compliance
at 11m27s. Server validation took 10m59s, CodeQL 9m12s and chat 5m23s.
Both root synchronization and all six explicit project CI/lock checks passed
using unmodified cuenv 0.55.0. The goal remains unmet.

Compilation took 185.08s; the builder job took 7m16s. All four workers started
within 17 seconds of the builder completing. Shared tests took
163.45/159.90/160.13/104.74 seconds with hash partitioning, reducing the previous
261-second maximum. The janitor regression passed in 0.014s.
Archive downloads still took 154–175 seconds, followed by approximately 70–79
seconds of import, runtime preparation and extraction before tests started.
The last worker completed at 15m46s; scheduling and completing the aggregate
gate added another 40 seconds. Cache qualification starts only after this
ordinary run, so its traffic did not influence these measurements.

The next trial restores each archive through the binary caches first, after
validating current-run metadata and its independently evaluated output path.
Local and remote archive builds are disabled. A fixed content manifest binds
the archive, filters, complete comparison inventories and runtime references;
cache hits are verified again before tests. Only the pinned client's exact
missing-output response permits the existing raw Actions fallback. Corruption,
unexpected paths and other cache errors fail closed. Raw fallback uploads remain
available, and new metrics expose restore, export and checksum costs.

Workers now use a no-compiler derivation and direct nextest execution, retaining
the same source/fixtures, environment and PostgreSQL setup/cleanup. Comparison
inventories are losslessly gzipped to avoid turning incidental metadata paths
into Nix runtime references; all ELF runtime roots remain unchanged. Four native
fixture workers passed with compiler/Cargo/Go/protoc commands blocked, including
helper execution and all eight inventory comparisons. These changes still need
the full four-worker live trial. The new producer manifest changes the archive
derivation. On a complete-output miss, its dependency-only Cargo artifact should
require real workspace compilation again; confirm that in the live Cargo
timings. This is an archive-derivation rebuild with unchanged Rust source, not
a changed-crate or cold-dependency trial.

## Cache-first archive trial: `cabddd00`

The [Rust workflow](https://github.com/waddle-social/waddle/actions/runs/35513007365)
finished in **13m14s**, but failed one group-DM reconciliation test. All 10,645
selected tests ran: 10,644 passed, one failed; exact identity comparison with
`f7525e51` found zero additions or removals. All other ordinary workflows passed
below 15 minutes. From the earliest ordinary workflow event to the final gate,
the run took 13m16s. This failed run does not satisfy the goal.

The builder took 7m26s and performed 182.92s of real workspace compilation;
Cargo reported 225 dirty units and 1,134 fresh dependency units. Rust source
was unchanged, and archive packaging changes triggered the rebuild. Every
worker restored the new archive through the binary cache and verified its
content; none downloaded the raw fallback.

| Shard | Cache restore/verify step | Preparation including extraction | Whole tests | Shared tests | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| 1 | 36s | 32.12s | 15.13s | 157.77s | Passed |
| 2 | 37s | 32.89s | 35.82s | 157.27s | Passed |
| 3 | 35s | 30.25s | 21.37s | 185.79s | One failed test |
| 4 | 39s | 34.52s | 9.56s | 96.50s | Passed |

The concurrent cache steps replaced 154–175s raw artifact downloads; minimal
workers reduced subsequent preparation from about 70–79s to 30–35s. Each worker
fetched 56 additional runtime paths, 163.5 MiB compressed. Archive metadata no
longer references `rust-minimal`; vendor and zstd-sys source references remain.
Do not claim those remaining dependencies were removed.

The failed test was
`admin::channels::group_dm_durable_reconciliation_tests::group_dm_rename_recovers_and_arms_the_committed_config_reservation`.
Its one-second recipient wait expired after it spawned a single outbox drain.
The handler schedules arming asynchronously, while that drain captures a fixed
eligibility timestamp and exits when no row is due. It can therefore run before
arming completes and never deliver the row. The initial correction added the
existing one-second readiness helper before taking the drain timestamp, but
selected the fixture's latest mutation coordinates. The next trial below
exposed why these are not necessarily the committed config coordinates.
Recipient timeout, write acknowledgement and exactly-once assertions remain
intact. The previously corrected janitor test passed in 0.011s.

## Changed-source readiness trial: `9a0c1c84`

The [Rust workflow](https://github.com/waddle-social/waddle/actions/runs/35516047908)
finished in **13m04s**, and every ordinary workflow completed within **13m07s**
of the earliest event. Nine workflows passed; Rust and
[XMPP server compliance](https://github.com/waddle-social/waddle/actions/runs/35516047854)
failed the same group-DM test at the new readiness barrier. This is not goal
acceptance. All 10,645 selected all-features test identities remained unchanged;
10,644 passed and one failed. XMPP server ran all 4,119 tests, with 4,118 passing.

The builder took 7m12s, including 192.26s of actual changed-source compilation:
225 dirty workspace units and 1,134 fresh dependency units. All four workers
restored through the binary cache in 45–49s and skipped raw fallback. Their
preparation took 24.47–28.77s, including extraction; the slowest shared test
phase took 165.71s. The final gate took four seconds.

Recovery commits an effect-free `Activate` mutation after the config commit.
The fixture's general coordinates therefore advance beyond the config
reservation. Waiting on that later revision selects a nonexistent outbox row,
which explains the readiness timeout in both configurations. The corrected
test must select the recorded `config_coordinates`, assert that exact row
exists, then await arming before capturing the drain clock. A new complete run
must validate that correction; no timeout expansion or test retry is justified.

## First green changed-source trial: `b321fc73`

All **11 ordinary workflows passed in 12m56s**, from the earliest event at
14:38:22 UTC to the last gate at 14:51:18 UTC. The
[Rust workflow](https://github.com/waddle-social/waddle/actions/runs/35517101851)
took **12m53s** from its own event. These durations include queueing, setup,
archive transfer, all tests and cache post steps. The separate provider
qualification waited for ordinary CI to finish and is not a required PR check.

The builder took 6m57s, with 184.27s of real workspace compilation, 225 dirty
units and 1,134 fresh dependency units. No OOM events occurred. All four workers
restored the current producer's archives through the binary cache in 53–58s;
raw fallback downloads were skipped. The final gate took four seconds.

All **10,645 selected identities passed**, with zero additions or removals
against the prior complete inventory; 213 binaries and one ignored test remain.
[XMPP server compliance](https://github.com/waddle-social/waddle/actions/runs/35517101853)
also passed all 4,119 tests. The corrected group-DM recovery test passed in
0.109s with all features and 0.050s in the XMPP configuration. It now selects
the recorded config coordinates, asserts the exact row exists, and retains the
original readiness/delivery deadlines, acknowledgement and exactly-one-drain
assertion. The janitor regression passed in 0.015s.

This establishes a successful changed-source result within both the 13-minute
working budget and 15-minute hard target. It is not a cold-dependency result or
evidence that the planned 20 representative runs have already passed. Main
publication remains unmeasured by this PR trial; no merge or deployment has
been performed.

## Final PR gate audit

The complete PR check audit also found SonarCloud security findings outside the
11 ordinary Actions workflows. The remediation confines helper file access to
the intended report/build directories, rejects traversal and symlink escapes,
uses atomic report writes, and derives Hestia upload arguments from freshly
evaluated fixed targets. Installer downloads require HTTPS both initially and
after redirects. Token permissions are scoped to the jobs that use them; no
scanner rule or quality gate is disabled. Shard selection and test coverage are
unchanged. The final commit must pass both Actions and SonarCloud before the PR
is ready.

The provider qualification workflow is now manual-only. Completed comparisons
support retaining FlakeHub for archive transfer: Hestia 3 and snapshots proved
seeded availability, while Namespace's successful authenticated seed was
followed by another empty warm volume. Detailed setup, restore, full-read and
post-step evidence is in the removed `docs/ci-cache-benchmarks.md` (see git history).

## Main publication latency and runner contention

[Main run 43592102868](https://github.com/waddle-social/waddle/actions/runs/43592102868)
took 49 minutes from push to the end of its last gate. Its 13 gate jobs queued
at 11:53; the first started at 12:09 and the rest followed at about one a
minute. `ciHelperContracts` (1m51) started at 12:22, and `nixTestLocal` (14m23)
could not ask for its 32-core builder until that finished. Each job spent about
40 seconds on Nix, cache and cuenv setup. Pull requests produced about 85
workflow runs that day against 15 pushes, on the same Namespace runners.

The `default` pipeline now has eight gates instead of thirteen:

| Job | Runner | Waits for | Runs |
| --- | --- | --- | --- |
| `fmt` | 32-core builder | nothing | `cargo fmt --check` |
| `nixTestLocal` | 32-core builder | nothing | helper contracts, then the four shards |
| `mainChecks` | profile | `fmt` | `checkCiDrift`, `checkSwitchableAlternativeProgram`, `checkAlertRules`, `checkXmppClientFfiBindings`, `renderDeployment` |
| `mainClippy` | profile | `fmt` | the Nix Clippy check that merge groups build (`nixClippy`) |
| `mainTest` | profile | `fmt` | the default-feature Nix test check (`nixDefaultTest`, `waddle-server-default-test`) |
| `mainDoctest` | profile | `fmt` | the Nix doctest check that pull requests build (`nixDoctest`) |
| `mainBuildImageStream`, `mainBuildExtensionModules` | profile | `fmt` | the release image and extension runtime builds |
| `publishContainerImage` | profile | every job above | publication |

cuenv 0.63.2 has no per-task runner, and a GitHub `runs-on` expression can
only tell jobs apart by their dependencies. The expression gives the builder
to a job that does not wait for `fmt`. That lets `nixTestLocal` request its
runner when the workflow starts; the price is that `fmt` (about a minute) also
runs on the builder and the other gates start after it. Matrix tasks would
select a runner by name, but 0.63.2 names the job `nixTestLocal-<value>` while
dependents still need `nixTestLocal`, which is not a valid workflow.

The plain `test` gate stays on `main` beside the shards. It builds the default
features (about 180 `not(feature = ...)` sites in the server crates compile only
there) and passes `--all-targets`; the shards build `--all-features --lib
--tests`. Neither selection contains the other.

Pull requests no longer start these lanes:

| Lane | Runner it used | Now runs | Pull-request coverage that remains |
| --- | --- | --- | --- |
| `waddle-integration` (a copy of every PR lane) | all of them | merge groups, dispatch | the original workflows |
| `namespaceRustChecks` `clippy`, `doctest` | Namespace profile | `main` (`mainClippy`, `mainDoctest`) | `nixClippy`, `nixDoctest`: same workspace, features and lints |
| `xmppServerCompliance` | Namespace profile | `main`, dispatch | none on pull requests; the Postgres, all-features shards run post-merge as `nixTestLocal` (2026-11) |
| `roomChildContract`, `spaceFanoutContract` | Namespace profile | `main`, dispatch | none; they gate nothing |
| `parentMoveNativePullRequest` | GitHub | `main`, dispatch (`parentMoveNative`) | its build closure repeats `nixClippy`, `nixFmt` and `nixBuildImageStream` |
| Android `deviceTests` | Namespace profile | `main`, dispatch | Android `pullRequest` |

`mainDoctest` builds the `waddle-server-doctest` Nix check instead of running
`cargo test --doc` from an empty target directory. The plain task compiled 729
crates for about 8 minutes to run 18 doctests; the Nix check takes its
dependencies from the shared artifact and is a cache hit when a pull request
already checked the same tree.

The measurements below describe the namespace `test` task, which
`namespaceRustChecks` and `mainTest` ran until 2026-11-25; both now build the
`waddle-server-default-test` Nix check (task `nixDefaultTest`) (see [Workspace member layers](#workspace-member-layers-2026-11)).
The namespace `test` task sets `CARGO_INCREMENTAL=0`. Its build is bounded by
one compiler process: `waddle-server` compiled with its unit tests takes about
7 minutes on a 4 vCPU runner and runs to the end of the build, after the plain
library (4.4 minutes) and about 3 minutes of third-party crates. All
integration test binaries together take under a minute, so the linker does not
matter. Measured on GitHub runners with `cargo test --no-run`, compared on the
same CPU model because runner speed varies more than the setting:

| CPU | Incremental on | Incremental off |
| --- | --- | --- |
| Xeon 6975P-C | 11m13s, 11m21s | 9m43s, 9m57s |
| EPYC 9V74 | 16m08s | 14m37s, 14m44s, 15m20s |
| EPYC 7763 | 18m28s, 18m29s | not sampled |

The target directory shrinks from 51 GB to 41 GB. mold on top of this showed
no gain in three runs.

The short pull-request checks share one job, as `mainChecks` does on `main`:
`pullRequestChecks` runs `checkCiDrift`, `checkSwitchableAlternativeProgram`,
`checkAlertRules`, `checkXmppClientFfiBindings`, `renderDeployment` and
`nixFmt`, and `rootSyncChecks` runs `checkAllCiDrift` and `checkRootSyncDrift`.
Each separate job spent about 75 seconds on Nix, cache and cuenv setup before
its command started, and a server pull request held eight of the 20 concurrent
GitHub job slots for these checks.

`namespaceRustChecks` keeps the default-feature suite on pull requests (since
2026-11-25 as the `nixDefaultTest` job): it is the only pull-request
lane that builds the default features, and it is a publish gate on `main`.
On `main`, `roomChildContract`, `spaceFanoutContract` and
`xmppServerCompliance` use GitHub runners, so they no longer take Namespace
runners from the publishing pipeline that the same push starts.

These are design expectations, not measurements. The account's Namespace
concurrency limit is unverified (see the 64 vCPU observation above); if it is
64 vCPU, `fmt` and `nixTestLocal` together fill it for the first minute.

## Pull request scope (2026-11)

Pull requests run light, important checks only. The `waddle-server-rustTests`
workflow (Postgres, all-features, four isolated shards on the 32-core Namespace
builder) no longer has a `pull_request` trigger, and `waddle-integration` no
longer contains it.

- **On pull requests:** the per-project `pullRequest` pipelines (server Nix
  lanes, `namespaceRustChecks` `nixDefaultTest`, chat, apps, website, design, colony,
  infrastructure) and `checkCiDrift`.
- **After merge:** automatic image publishing waits for the default-feature
  Turso/SQLite suite and the remaining build and rollout gates.
- **On server releases:** published tags matching `waddle-server-v*` run the
  PostgreSQL shards, including every test in `.config/required-cluster-tests.txt`,
  and the standalone PostgreSQL server XMPP suite.
- **On demand:** run the shards on a branch with
  `gh workflow run waddle-server-rusttests.yml --ref <branch>`.
- **Runners:** the `website`, `design`, `colony` and `infrastructure/waddle.cloud`
  pull-request lanes use free `ubuntu-24.04` GitHub-hosted runners (the repository
  is public), as `chat` and the server Nix lanes already did. Deploy and `default`
  pipelines are unchanged.

Earlier sections that describe the pull-request shard lane are historical
measurements and were not rewritten.

## Measuring CI spend

```sh
GITHUB_TOKEN=... bun scripts/ci-cost-report.ts --repo waddle-social/waddle --days 7 [--json] [--rate <class>=<usd-per-minute>]
```

Add `--stdin` to aggregate saved jobs JSON from standard input offline. The unit is
vCPU-minutes for Namespace Linux shapes (`nscloud-*-NxM` uses N;
`namespace-profile-linux-x86` uses `--profile-vcpu`, default 8) and plain
minutes for macOS. GitHub-hosted minutes are listed but weighted 0. Cancelled
and failed jobs count. Shares are of weighted units, not dollars.

## Workspace member layers (2026-11)

Every Rust lane took third-party dependencies from a cached Crane artifact but
recompiled all 16 workspace members whenever any source file changed. On
25 November an
[11-file `waddle-server` change](https://github.com/waddle-social/waddle/commit/960163dfd309fadeee65ba1571ecab944afbaac9)
recompiled every member in the test archive:
[573.96 s](https://github.com/waddle-social/waddle/actions/runs/45670527959/job/139423534813)
against [581.54 s](https://github.com/waddle-social/waddle/actions/runs/45668740045/job/139397915555)
for its parent, with the same dependency output restored from FlakeHub. `mainTest` and `mainClippy`
were worse: they ran Cargo in an empty sandbox, and the default-feature suite
compiled all 675 packages with one job (30 minutes) for every change.

`mkMemberLayers` in `flake.nix` adds two cached layers between the dependency
artifact and each lane. The base layer compiles every member except
`waddle-xmpp` and `waddle-server`; the second adds `waddle-xmpp`. Of 395 recent
commits that touched Rust sources, 181 changed only `waddle-server` and at least 112 more
changed `waddle-xmpp` without a base crate. A layer runs its lane's own compile
command over Crane's dependency stub source with the layer's members restored
from separate store paths, so a `waddle-server` edit leaves both layer
derivations unchanged and the lane compiles only `waddle-server`. A change to a
base crate rebuilds both layers, as dependents must.

| Lane | Layers built with | Dependency artifact |
| --- | --- | --- |
| Test archive (`nixTestLocal`) | its nextest arguments, mold, no self RPATH | `waddle-server-check-deps` |
| `nixClippy`, `mainClippy` | `cargo clippy` with the lane's lints | `waddle-server-check-deps` |
| `nixDoctest`, `mainDoctest` | `cargo test --doc` | `waddle-server-check-deps` |
| `nixXmppServerTests` | its nextest arguments and mold | `waddle-server-test-deps` |
| `nixDefaultTest`, `mainTest` (new Nix check) | `cargo nextest run --all-targets`, `test` profile | new default-feature artifact |

Cargo reuses a layer only when the fingerprint matches, so each layer receives
the lane's arguments from one shared definition. Freshness compares source
mtimes, which Nix sets to the same value for every file; reuse is sound because
a layer's inputs contain every file its members compile from, and a member that
reads anything else fails to build in the layer. Stubbed members carry Crane's
store-path build script and never match the real crates. The production test
archive checks Cargo's JSON messages with `scripts/check_member_layer_reuse.py`
and fails if a member other than `waddle-server` was compiled. The benchmark
archives in `ci/runner-benchmark` still compile every member from the
dependency artifact, so their timings remain comparable with earlier runs.

The default-feature check keeps that suite's `test` profile (debug assertions
and overflow checks on), its `--all-targets` selection and one Cargo job for
the 16 GB profile runner. It runs with the same test environment and fixture
files as the other Nix test lanes. Selected integration runs and `main` build
the same derivation. A runner can substitute a prior result when the source
inputs match and the output is available in a configured binary cache. The server `test` and `clippy` tasks still run plain Cargo
through the namespace project, so they work locally on any host.

`flake.nix` checks at evaluation time that every workspace member and every
first-party path dependency in `server/Cargo.toml` is either in a member layer
or `waddle-server`. A new crate must be added to `memberLayerPaths`; otherwise
evaluation fails with that instruction rather than the archive's reuse guard
failing later.

The dependency artifact changes when its inputs change, including `Cargo.lock`
and the toolchain. The default suite writes a Cargo freshness report for every
workspace member and a JUnit report for the executed tests to its Nix output.

### Sandboxed builds are required

Cargo's identity for a workspace crate includes its absolute path. Inside the
Nix sandbox every derivation builds in `/build/source`, so a layer and its lane
agree. On an unprivileged Namespace runner Nix logs "auto-disabling sandboxing"
and builds each derivation in a random directory instead; every member is then
recompiled in every layer and in the lane. `mainDoctest` on `main` ran that way
before this change. The server default pipeline's profile runner and the
`namespaceRustChecks` job now request
`namespace-profile-linux-x86;container.privileged=true`; the builder already
ran privileged.

### Namespace Nix volume measurements (2026-11-26)

`waddle-ci-cache-benchmark.yml` with `scope=namespace-volume` builds the Clippy
lane on a tagged Namespace Nix volume with `cache.nixos.org` as the only
substituter (no FlakeHub, no Hestia), then probes it from later jobs after a
one-line `waddle-server` edit. Each probe lands on whichever 8x16 machine
Namespace allocates.

| Run | Job | Sandbox | Volume at start | Derivations rebuilt | Lane compiled | Build |
| --- | --- | --- | --- | --- | --- | ---: |
| [Trial 1](https://github.com/waddle-social/waddle/actions/runs/45729048907) | seed | no | empty | all | 16 members | 22.8 min |
| | probe, right after | no | empty | all | 16 members | 19.4 min |
| | probe, +10 min | no | 7.7 GB, deps and layers | lane only | 16 members | 11.1 min |
| [Trial 2](https://github.com/waddle-social/waddle/actions/runs/45738046103) | seed | yes | empty | all | waddle-server | 17.1 min |
| | probe, right after | yes | empty | all | waddle-server | 17.1 min |
| | probe, +10 min | yes | 7.6 GB, deps and layers | lane only | waddle-server | 9.2 min |

A job that starts right after a new volume generation is committed lands on a
machine without it, as Namespace's onboarding documentation describes; ten
minutes later both trials found the full volume on a different machine. These
are two samples, not a hit rate. In the Clippy lane `waddle-server` alone takes
about 10 minutes at one Cargo job, so reusing the other members saves about a
minute there; the larger saving is the dependency artifact and layers, about
five minutes on this runner, which a warm volume supplies. Lanes that build
test targets reuse more, because the other members' test binaries are a larger
share of their work.

### Default-feature suite on fresh runners (2026-11-26)

The `namespace-test-volume` experiment used an unedited seed and four fresh
16-core, 32 GB runners with the same one-file `waddle-server` test change.
The seed reported `/nix` cached. All three probes requested its exact volume
tag. Each received an empty store before the build.

| Run | Workspace layers and deps present at start | Full job |
| --- | --- | ---: |
| [Cold control](https://github.com/waddle-social/waddle/actions/runs/45807772159/job/139867426289) | None | 25m 24s |
| [Immediately after seed](https://github.com/waddle-social/waddle/actions/runs/45807772159/job/139881129699) | None | 24m 36s |
| [10 minutes after seed](https://github.com/waddle-social/waddle/actions/runs/45807772159/job/139886248328) | None | 24m 48s |
| [37 minutes after seed](https://github.com/waddle-social/waddle/actions/runs/45807772159/job/139899701838) | None | 26m 45s |

All four edited runs passed the original 13,670 tests and the added test,
with 10 skipped. Each built the workspace layers locally and then compiled
only `waddle-server` in the final derivation. These timings measure cold
builds. Production Rust jobs use Hestia for binary substitution (FlakeHub Cache was removed).

The [explicit-transfer trial](https://github.com/waddle-social/waddle/actions/runs/45821545253)
measured the same edit on two fresh runners with identical CPU and memory.
The seed exported the workspace layers and their dependencies in
7s and uploaded a 4.11 GiB artifact in 24s.
The consumer checked that the three outputs were absent, downloaded the
artifact in 38s, verified and imported its closure in
34s, then built the edited test output.

| Fresh runner | Input layers present at build start | Nix build and tests | Full job |
| --- | ---: | ---: | ---: |
| [Cold](https://github.com/waddle-social/waddle/actions/runs/45821545253/job/139914791736) | 0 of 3 | 25m 22s | 25m 55s |
| [Warm](https://github.com/waddle-social/waddle/actions/runs/45821545253/job/139928721794) | 3 of 3 | 19m 12s | 20m 50s |

The warm consumer saved **5m 05s (19.6%)**, including setup,
download, import and cleanup. Both ran the same 13,671 tests with 10 skipped.
Only `waddle-server` compiled in the warm run. All 15 other workspace members
were fresh. This comparison measures the combined third-party and workspace
layers. Queue wait and the separate seed job are excluded.
