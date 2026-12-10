# writer-latency

A manual benchmark of the acknowledgement latency of the per-tenant writer:
`waddle_tenancy::TenantDb::transaction` on real tenant files built from the real
baseline schema. It answers one question: at what message rate does a tenant's
acknowledgement p99 stay under 50 ms, and does one tenant's load affect another's.

It is a separate Cargo workspace, like the other crates in `experiments/`. It is
not a member of the server workspace, no CI job builds or runs it, and nothing in
the server depends on it. It uses a path dependency on `crates/waddle-tenancy`;
its `Cargo.lock` was seeded from `server/Cargo.lock`, so turso and the shared
dependencies are the shipped versions.

## Run

From `server/experiments/writer-latency/`:

```sh
export CARGO_TARGET_DIR=/path/to/target CARGO_INCREMENTAL=0
cargo build --release --locked          # the profile the server ships: opt-level "z", fat LTO
cargo build --profile perf --locked     # same, opt-level 3, for comparison

B=$CARGO_TARGET_DIR/release/writer-latency
$B --load open   --shape full  --rate 50                         # one tenant, 50 msg/s Poisson
$B --load closed --shape full  --producers 16                    # saturation throughput
$B --tenants 8 --hot-tenant --producers 16 --rate 5              # one saturated tenant, 7 cold
$B --tenants 50 --rate 5 --shape full                            # many tenants
$B --group-commit-max 1 ...                                      # no batching
$B --group-commit-budget-ms 100 ...                              # a larger batch budget
$B ... --jsonl results.jsonl --label my-config                   # keep a JSON line per run
TMPDIR=/dev/shm $B ...                                           # Turso temp files on tmpfs (see Caveats)
```

The measured results and their interpretation are in the report
`scaling/phase-a-latency-benchmark.md` (not in this repository); the headline
numbers are in the pull request that added this crate.

Defaults: 5 s warm-up, 20 s measured, group commit cap 16 and budget 10 ms (the
`TenantDbOptions` defaults), 1000 seeded SM streams, sessions and users per tenant
file, 2 tokio workers for the load generator. `--help` lists every flag. Each run
is one process with fresh files under `--dir` (default: the system temp directory;
point it at the disk you want to measure) and prints a human table; with `--jsonl`
it also appends one JSON object per run.

Run each configuration at least twice, in separate processes, and keep the machine
quiet: the tails move by 2x with a concurrent build.

## The message

One ingress message is 34 statements against 13 tables, in the order the server
commits them (a direct message to an offline recipient): stream lock, alias lookup
and insert, canonical message insert, effect-intent insert and reloads, SM
reference, stream frontier update, the sender's and the recipient's archive
(counter lock, two lookups, counter allocate, `mam_messages` insert, archive
dispatch, effect receipt), two inbox upserts, SM session counters, acknowledged
window, `pending_delivery` insert, receipt and terminalize. The SQL text is copied
from the server (`ingress_substrate`, `ingress_uow`, `waddle-xmpp` MAM storage,
`inbox`, `waddle-sm`); see the header of `src/shape.rs`. Three values are fed
forward inside the closure as the real code does: the stream's handled ordinal
(statement 1 into 12) and the two archive sequence numbers (14-18, 21-25).

`--shape light` runs 10 of them (3, 4, 7, 11, 14, 17, 18, 29, 30, 32): the minimum
faithful subset, 7 writes and 3 row-returning statements across 9 tables.

All statements of a message run in one `TenantDb::transaction` closure and the
message is acknowledged when the commit that contains it returns. Statement
parameters are built before the clock starts.

Not modelled: admission reads, live delivery to online resources, carbons and
notifications, MUC and rooms, SM unacked appends, maintenance sweeps and reads that
share the writer thread, and the XMPP, actor and WebSocket layers above the writer.

## Load

* **open** (`--load open`): Poisson arrivals at `--rate` messages per second per
  tenant, fixed seed (`--seed`, each tenant derives its own stream). One task per
  message. Latency is from handing the message to `TenantDb::transaction` to its
  acknowledged commit, so it includes queueing behind earlier work. If a tenant
  already has `--max-inflight` (5000) messages in flight, further arrivals are
  counted as `shed` and not sent. Above the saturation rate the queue grows for the
  whole run and the latency is a function of the run length: read those rows as
  "overloaded", not as a latency.
* **closed** (`--load closed`): `--producers` producers per tenant, each sending
  its next message when the previous one is acknowledged. This measures saturation
  throughput; latency is just producers / throughput (Little's law), so use open
  loop to judge a latency target.
* `--tenants N`: N tenant files, each with its own `TenantDb` (its own writer
  thread and two reader threads), in one process.
* `--hot-tenant`: tenant 0 is closed loop with `--producers`; tenants 1..N-1 are
  open loop at `--rate`. Results are reported as group `hot` and group `cold`, so
  the cold tenants' latency is separate.

## What the numbers mean

* `msg/s`: messages whose enqueue fell in the measured window and that were
  acknowledged, divided by the window length. `offered` is how many arrivals the
  generator produced in the window.
* `p50ms`, `p95ms`, `p99ms`, `maxms`: exact, from the sorted samples of the group
  (nearest rank); for a multi-tenant group all tenants' samples are pooled.
  `per-tenant p99` gives the smallest, median and largest p99 over the tenants.
* `batch` and `commits`: mean batch size and number of group commits in the
  measured window, from `TenantDb::tx_stats()` (`batch_members / commits`). They
  cover the same window as the latency samples; they include messages enqueued
  before it.
* `hit%`: writer prepared-statement cache hits over hits + fills + first uses +
  ineligible, from `TenantDb::stmt_cache_stats()`, over the measured window.
* `shed`, `err`: arrivals not sent because the in-flight bound was reached, and
  transactions that returned an error (the first error text goes to stderr).
* JSON only: the PRAGMAs read from the writer connection (`journal_mode`,
  `synchronous`, ...), the build's opt-level, CPU and kernel, the load average
  before and after, and an **fsync probe** run in the data directory before and
  after the load: p50, p95, p99 and max of a 4 KiB overwrite and a 4 KiB append
  (1000 samples each) and a 256 KiB append (250 samples), each followed by
  `fdatasync`: the cost floor of one commit on this disk. With `--tenants` above 1
  it also runs `parallel_append_128k`: one thread per tenant (at most 64), each
  appending 128 KiB and calling `fdatasync` back to back, which shows what many
  files committing at once cost on this disk and file system. One ingress message
  dirties tens of pages (13 tables and their indexes), so a commit writes
  roughly 250 KiB to the WAL.
* JSON `unfinished_at_drain`: messages that started inside the window and had not
  finished when the drain timeout ended.

## Caveats

* The disk decides how much group commit matters. A local virtio disk with a
  write-back cache makes `fdatasync` cost 0.1 to 0.3 ms, so the writer is CPU-bound
  and batching helps little. A replicated volume with a 1 to 5 ms fsync moves the
  balance toward fsync. The probe prints what this disk does; nothing here
  simulates a slower one, because a delay added outside the engine (after the
  commit returns) would not hold the writer thread as a real fsync does and would
  misstate batching.
* The temporary directory matters. Turso creates and removes a temp directory and
  file under `TMPDIR` for several statements of every message (about 7 for the full
  shape, `strace -f -e trace=mkdir` shows them). On an ext4 `/tmp` with many tenant
  writers this costs more than the statements' CPU and dominates the tail (50
  tenants at 5 msg/s: pooled p99 of 120 to 420 ms, against 10 to 23 ms with
  `TMPDIR=/dev/shm`). Say which one you used when quoting a number; `--dir` moves
  only the data files.
* Group commit admits queued commands only until the budget (`--group-commit-budget-ms`,
  default 10) is used up, so a message that takes 4.6 ms gives a mean batch of about
  3 at saturation, however many producers wait.
* Build profile: the server ships `opt-level = "z"` with fat LTO. The `release`
  profile of this crate repeats that; `--profile perf` is opt-level 3. Say which
  you used when quoting a number.
* The load generator shares the CPUs with the writers. With few cores, many
  tenants measure CPU contention as much as the writers.
* The seeded files are small (about 2 MB plus what the run writes); page cache,
  B-tree depth and checkpoint behaviour on large files are not exercised.
* One closure per message. Real transactions of today's code are separate, and
  there are more of them per stanza than modelled.
* Percentiles of a 20 s window at 5 msg/s rest on about 100 samples per tenant:
  the p99 of one cold tenant is its second-largest sample. Look at the pooled group
  p99 or at several runs.
