# SFU store trial, 20 December 2026

**Use Valkey.** Valkey 9.2.2 with Sentinel passed with the SFU and the
recorder, so the Redis fallback was not needed or tried. Calls that are running
do not notice a failover. New joins do: for up to 10 seconds when the primary
crashes, and for as long as the old primary hangs or cannot be reached.

This is the compatibility pass of
[#1534](https://github.com/waddle-social/waddle/issues/1534). It ran on one
computer. Nothing was installed in production, and the SFU there does not use
a store yet ([#1535](https://github.com/waddle-social/waddle/issues/1535)).

## What we ran

The [trial scripts](../../infrastructure/waddle.cloud/scripts/store-trial/README.md)
run the store with the chart's own files. All media is generated.

| Part | Version |
| --- | --- |
| Store | Valkey 9.2.2: a primary, a replica and 3 sentinels, with a password on the data and another on the sentinels |
| SFU | LiveKit v1.14.1, the version in the chart. The issue asks for v1.13.11, which the chart has left since |
| Recorder | LiveKit Egress v1.15.0 |
| Call | 2 cameras, 1 microphone, 2 listeners |
| Computer | Apple M1 Pro, Docker 29.10.2 on arm64, 10 CPUs and 12.5 GB of memory, busy with other builds |

| Required | Result |
| --- | --- |
| Call setup | Passed. The room is mapped to its SFU in the store |
| Recording | Passed. One ran through a failover and completed: 35 s of H.264 and AAC, decoded without errors |
| Store restart | Passed, for the data pods and for the whole store. The room was still mapped |
| Failover during a call | Passed, 13 times. The last write was kept, and the call went on without a reconnect |

An SFU that has the data password but not the sentinel password stops with
`NOAUTH Authentication required.`

## What new joins notice

A participant tried to join the running call every quarter second, and another
tried to start a new call. Normally that takes about 10 ms. Each row is 3 runs,
4 for the crash. Times count from the moment the primary was taken away.

| The primary | Replica promoted | Joins work again | Joins refused before that |
| --- | ---: | ---: | --- |
| hands over before it stops | 1.3 to 1.4 s | at once, some after a wait of 3 s | at most 1 of 64 to 75 |
| crashes, back after 20 s | 6.0 to 6.1 s | after 8.5 to 9.5 s | 7 to 14 |
| hangs, killed after 30 s | 6.4 to 6.6 s | after 30 to 31 s | 94 to 98 |
| is unreachable for 60 s | 6.4 to 6.7 s | after 71 to 72 s | 244 to 251 |

| Restart of | Ready again | Joins work again |
| --- | ---: | ---: |
| both data pods | 7.7 s | after 6.7 s |
| the whole store | 9.1 s | after 7.0 s |

A refused join got HTTP 500. The listeners' media never paused: measured every
0.2 s, it never fell below a tenth of the usual traffic.

### A primary that hangs or disappears

The replica is promoted after 6 to 7 seconds, but most joins fail until the old
primary's connections break. With an old primary that was frozen or cut off
for 100 seconds, joins failed for 112.

The likely reason is in the code. When the primary changes, the SFU's Redis
client (go-redis v9.23.0) closes the connections it uses for commands, but not
those that wait for messages. LiveKit's message bus waits on those without a
time limit. We read this, and did not prove it with a changed client.

- The store's liveness probe therefore kills a frozen primary early. In
  Kubernetes it took 23 and 25 seconds.
- Nothing in the store helps when the primary's **node** disappears. That
  matters from #2100 on, when there is more than one node. #1535 should decide
  what the SFU does then, such as a TCP timeout or a restart.

## Choices that the trial changed

- **Sentinels notice one after another.** When all 3 noticed at the same
  moment, they could split the vote, and the next election had to wait. With
  a `failover-timeout` of 15 s one promotion took 37 s, and with 5 s still 16 s. The second and third sentinel now wait
  0.5 and 1 s longer. In 14 crashes each on an overloaded computer, this took
  the slowest promotion from 16.3 to 7.7 s, and the aborted elections from 3
  to none. The normal case is about half a second slower.
- **A data pod believes two sentinels, not one.** After all pods were replaced
  together, one outdated answer left two primaries for a short time.
- **Changed scripts get a new ConfigMap.** With a fixed name, running pods saw a
  renamed probe before they were replaced. Within 90 seconds, all 5
  were restarted.
- **No `min-replicas-to-write`.** With 1, the store refuses every write when
  its only replica is gone (`NOREPLICAS`), which is the case after each
  failover. The price is that an old primary that was cut off accepts writes
  until it is reachable again, and then loses them.
- **Memory is no concern yet.** The primary peaked at 2.3 MB of data for this
  one call, of the 128 MB it may use. We did not measure many calls.

## In Kubernetes

`cluster.sh` installed the chart twice in kind (Kubernetes v1.35.8, Cilium
1.19.1), without calls. All of it passed:

| Event | Result |
| --- | --- |
| Primary's pod deleted | Replaced as primary after 1.4 s. The pod came back with another address, as the replica |
| Primary's process killed | Back as the primary after 10.5 s, with its data |
| Primary's process frozen | Replaced after 7.3 s, killed by kubelet after 22.9 s |
| All 5 pods deleted at once, 3 times | Ready after 9 to 23 s, with one primary and the data |
| Node restarted | Ready after 63 s, same primary, with the data |
| Store updated while written to | Data kept. 6 rounds of writes were refused during the handover |
| Both data pods restarted while the sentinels were gone | They used their own last roles: one primary, the data kept. The sentinels agreed with it when they were back |
| Update that renames the probes, then its rollback | Data kept in both directions |
| Passwords changed | All pods use the new ones, data kept |
| Store turned off and on | The SFU's pod stayed, and the data came back |
| Network policy | The release's own SFU and recorder reach the store. Another release's and an unrelated pod do not |

## What this does not show

- Production is amd64. The image is pinned for both, but only arm64 ran.
- There was no TLS, no production configuration and no real network between
  the parts. Both scripts ran on one computer.
- The call was small, and the participants were LiveKit's command-line client,
  not Waddle's apps.
- The SFU and the store have not run together in Kubernetes (#1535).

The failover must therefore be repeated in production, during a call, before
#1534 is done.
