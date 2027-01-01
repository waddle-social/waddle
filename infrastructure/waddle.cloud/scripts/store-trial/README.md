# SFU store trial

Runs the [SFU chart's store](../../charts/livekit-sfu/README.md#store) on one
machine, with the chart's own scripts, and breaks it. Repeat it before bumping
the store, the SFU or the recorder. The result that chose Valkey is in
[docs/research](../../../../docs/research/livekit-store-trial.md), for
[#1534](https://github.com/waddle-social/waddle/issues/1534).

Both scripts use generated media and random passwords, keep the recording in a
temporary folder, and remove every container, volume, network and cluster they
made, also when they fail, unless you ask them to keep it. They never use your kubeconfig. Run one at a time:
they compete for the CPU.

## With a real call: `trial.py`

Needs Docker with 10 GB of memory and Python 3.12 or newer. With `ffmpeg`
installed it also decodes the recording.

```sh
python3 trial.py > report.json
```

It exits with 0 only if every [required check](#required-checks) passed.

It starts the store, the SFU and the recorder, joins a call with 2 cameras, a
microphone and 2 listeners, and records it through a failover. Then it takes
the primary away in 4 ways, 3 times each (`--rounds`), and stops the whole
store twice. It takes about 11 minutes.

| Kind | What happens to the primary |
| --- | --- |
| `crash` | Its process is killed. It is started again after 20 s. |
| `freeze` | It stops answering, and is killed after 30 s, as the chart's liveness probe does. |
| `unreachable` | It loses its network for 60 s and keeps running. |
| `handover` | It is stopped as Kubernetes stops a pod, and first hands over. |

### Required checks

The trial names each failed check on stderr as `FAILED: …`, still prints the
whole report, and exits with 1. A bump must not be merged then.

- The store and the sentinels refuse a client without a password, and an SFU
  without the sentinel password stops with `NOAUTH`.
- The room is mapped to its SFU in the store, also after both restarts
  (`call_still_mapped`).
- Every failover keeps the last write (`last_write_kept`).
- The recording goes on through a failover, completes without an error, and
  can be decoded. Without `ffmpeg` only its size is checked.
- The store takes writes without a replica.
- Both publishers are still in the call at the end, without a reconnect.

The trial also stops and exits with 1, without a report, if a step does not
happen in time, such as a promotion within 90 s.

### Measurements

The rest of the report is measured and has no limit, because it depends on the
computer. Compare it with the last result in
[docs/research](../../../../docs/research/livekit-store-trial.md).

During each failover and restart, a new participant joins the running call
every quarter second, and another starts a new call. For both, the report has:

- `failed`, `errors`: joins that were refused.
- `affected_from_s`, `affected_until_s`: from the first to the end of the last
  join that failed or took more than a second, counted from the break.
- `promoted_s`: when the replica became the primary.
- `media_to_callers.longest_silence_s`: the longest time in which the listeners
  got less than a tenth of their usual traffic, measured every 0.2 s.

The store and the SFU are the images in the chart's `values.yaml`. The recorder
is not in the chart before
[#1564](https://github.com/waddle-social/waddle/issues/1564), so pass a new one
with `--recorder-image`. `--store-image` and `--sfu-image` try other versions
than the chart's. `--keep` leaves everything running to look at, and prints the
names and the folder with the recording. Remove them yourself afterwards.

The tests of the script need no Docker:

```sh
python3 -B -m unittest
```

## In Kubernetes: `cluster.sh`

Needs Docker, `kind`, `kubectl`, `helm` and `jq`. It creates a cluster with
Cilium in the version production uses, and installs two releases of the chart
with the store on. It checks what the Docker run cannot:

- the pods find each other again when their addresses change;
- the network policies admit the release's own SFU and recorder, and refuse
  the other release's and an unrelated pod;
- kubelet's probes end a frozen primary;
- the SFU stays ready and does not restart when the whole store is away for 90 s;
- an SFU that is killed forgets its rooms, and keeps the recordings;
- after all pods or the node restart there is one primary, with the data;
- with the sentinels gone, the data pods come back with one primary;
- an update that renames the probes, its rollback, new passwords, and turning
  the store off and on again.

```sh
./cluster.sh          # about 9 minutes
KEEP=1 ./cluster.sh   # leaves the cluster running
```

There is no call in this one.
