"""Run the chart's store with a real SFU and recorder in local Docker, break it, and measure calls.

Prints one JSON report to stdout and progress to stderr, and exits with 1 if a
required check failed. Media is generated, credentials are random for each run,
and everything it creates is removed, unless --keep is given.
"""

import argparse
import base64
import contextlib
import hashlib
import hmac
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time

# The recorder is not in the chart yet (#1564). The store and the SFU are.
EGRESS = "livekit/egress:v1.15.0@sha256:ac244a40268ce1dd1510fbff6eb529609ec68aceff1602343f79be8ca08c355b"
CLI = "livekit/livekit-cli:v3.0.2@sha256:c9b4ac38e81d7eecb261ae7854e53750e1519e1d3f16239d56f4fadd25f8620c"

# The chart's own scripts and settings, run with the names a release would have.
CHART = Path(__file__).resolve().parents[2] / "charts/livekit-sfu"
FILES = CHART / "files/store"
RELEASE = "trial"
NAMESPACE = "calls"
STORES = [f"{RELEASE}-store-{i}" for i in range(2)]
SENTINELS = [f"{RELEASE}-store-sentinel-{i}" for i in range(3)]

LABEL = "social.waddle.trial=sfu-store"
STORE_SCRIPT = "/etc/store/store.sh"
MARKER = "trial:marker"


def log(message):
    print(f"[{time.strftime('%H:%M:%S')}] {message}", file=sys.stderr, flush=True)


def chart_image(path):
    """The image at a path such as "store.image" in the chart's values, whose repository and tag are adjacent."""
    keys, found = [], {}
    for line in (CHART / "values.yaml").read_text().splitlines():
        if match := re.match(r"( *)([\w-]+):(?: +([^\s#]+))?", line):
            keys[len(match[1]) // 2:] = [match[2]]
            found[".".join(keys)] = match[3]
    return f"{found[path + '.repository']}:{found[path + '.tag']}"


def run(*args, check=True, timeout=120):
    result = subprocess.run(args, capture_output=True, text=True, timeout=timeout)
    if check and result.returncode:
        raise RuntimeError(f"{' '.join(args[:4])}: {result.stderr.strip() or result.stdout.strip()}")
    return result


def wait_for(what, probe, timeout=60, interval=0.25):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        with contextlib.suppress(Exception):
            if value := probe():
                return value
        time.sleep(interval)
    raise RuntimeError(f"timed out after {timeout}s waiting for {what}")


# How long the old primary stays away. Kubelet kills a frozen pod after about
# 30 s: the chart's liveness probe. Nothing ends an unreachable one.
AWAY = {"crash": 20, "freeze": 30, "unreachable": 60, "handover": 15}


def dns(pod):
    return f"{pod}.{pod.rsplit('-', 1)[0]}.{NAMESPACE}.svc"


class Trial:
    def __init__(self, options, work):
        self.options = options
        self.work = work
        self.id = "waddle-store-trial-" + secrets.token_hex(3)
        self.store_password = secrets.token_hex(24)
        self.sentinel_password = secrets.token_hex(24)
        self.api_key = "trial" + secrets.token_hex(4)
        self.api_secret = secrets.token_hex(32)
        self.containers = []
        self.volumes = []

    # Docker

    def start(self, name, *args, network=None):
        run("docker", "run", "-d", "--name", f"{self.id}-{name}", "--network", network or self.id,
            "--label", LABEL, *args)
        self.containers.append(name)

    def docker(self, *command):
        """Run a docker command on containers, given without the trial's prefix."""
        run("docker", *[f"{self.id}-{part}" if part in self.containers else part for part in command])

    def running(self, name):
        return run("docker", "inspect", "-f", "{{.State.Running}}", f"{self.id}-{name}").stdout.strip() == "true"

    def port(self, name, port):
        return int(run("docker", "port", f"{self.id}-{name}", str(port)).stdout.split(":")[1])

    def cleanup(self):
        for command in [*(("rm", "-f", "-v", f"{self.id}-{name}") for name in self.containers),
                        *(("volume", "rm", "-f", volume) for volume in self.volumes), ("network", "rm", self.id)]:
            try:
                run("docker", *command)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                log(f"could not clean up: {error}")

    # Store

    def start_pod(self, pod, command):
        volume = f"{self.id}-{pod}"
        run("docker", "volume", "create", "--label", LABEL, volume)
        self.volumes.append(volume)
        self.start(
            pod, "--network-alias", dns(pod), "--read-only", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges", "-v", f"{volume}:/data",
            "-v", f"{FILES}:/etc/store:ro", "-e", f"POD_NAME={pod}", "-e", f"POD_NAMESPACE={NAMESPACE}",
            "-e", f"STORE={RELEASE}-store", "-e", f"STORE_PRIMARY_NAME={RELEASE}",
            "-e", f"STORE_PASSWORD={self.store_password}", "-e", f"STORE_SENTINEL_PASSWORD={self.sentinel_password}",
            "-e", "STORE_MAX_MEMORY=128mb", "-e", f"STORE_DOWN_AFTER_MS={self.options.down_after_ms}",
            "-e", f"STORE_FAILOVER_TIMEOUT_MS={self.options.failover_timeout_ms}",
            "--user", "999:999", "--entrypoint", "sh", self.options.store_image, STORE_SCRIPT, command)

    def cli(self, pod, *args, password=None):
        is_sentinel = pod in SENTINELS
        if password is None:
            password = self.sentinel_password if is_sentinel else self.store_password
        return run("docker", "exec", "-e", f"VALKEYCLI_AUTH={password}", f"{self.id}-{pod}", "timeout", "2",
                   "valkey-cli", "-p", "26379" if is_sentinel else "6379", *args, check=False).stdout.strip()

    def ready(self, pod):
        kind = "sentinel" if pod in SENTINELS else "store"
        return run("docker", "exec", f"{self.id}-{pod}", "sh", STORE_SCRIPT, "probe", f"{kind}-ready",
                   check=False).returncode == 0

    def wait_ready(self, pods=STORES + SENTINELS):
        for pod in pods:
            wait_for(f"{pod} to be ready", lambda pod=pod: self.ready(pod), timeout=90)

    def primary(self):
        """The primary that every running sentinel names."""
        names = {self.cli(pod, "SENTINEL", "get-master-addr-by-name", RELEASE).split("\n")[0]
                 for pod in SENTINELS if self.running(pod)}
        if len(names) == 1:
            return next(pod for pod in STORES if dns(pod) in names)
        return None

    def role(self, pod):
        return self.cli(pod, "ROLE").split("\n")[0]

    # SFU

    def redis_config(self):
        """What the chart puts in the ConfigMap <release>-store-connection: no passwords."""
        return {"sentinel_master_name": RELEASE, "sentinel_addresses": [f"{dns(pod)}:26379" for pod in SENTINELS]}

    def start_sfu(self, name="sfu", sentinel_password=True):
        config = {"port": 7880, "rtc": {"udp_port": 7882, "tcp_port": 7881,
                  "use_external_ip": False}, "room": {"empty_timeout": 5, "departure_timeout": 5},
                  "redis": self.redis_config()}
        passwords = {"LIVEKIT_REDIS_PASSWORD": self.store_password}
        if sentinel_password:
            passwords["LIVEKIT_REDIS_SENTINEL_PASSWORD"] = self.sentinel_password
        self.start(name, "-p", "127.0.0.1::7880", "-e", f"LIVEKIT_KEYS={self.api_key}: {self.api_secret}", "-e", f"LIVEKIT_CONFIG={json.dumps(config)}",
                   *[part for name, value in passwords.items() for part in ("-e", f"{name}={value}")], self.options.sfu_image)

    def token(self, identity="", **video):
        def part(value):
            return base64.urlsafe_b64encode(value).rstrip(b"=")
        now = int(time.time())
        claims = {"iss": self.api_key, "sub": identity, "nbf": now - 10, "exp": now + 3600, "video": video}
        body = part(b'{"alg":"HS256","typ":"JWT"}') + b"." + part(json.dumps(claims).encode())
        return (body + b"." + part(hmac.new(self.api_secret.encode(), body, hashlib.sha256).digest())).decode()

    def api(self, method, service="RoomService", timeout=10, **body):
        connection = http.client.HTTPConnection("127.0.0.1", self.sfu_port, timeout=timeout)
        with contextlib.closing(connection):
            token = self.token(roomCreate=True, roomList=True, roomAdmin=True, roomRecord=True, room=body.get("room", ""))
            connection.request("POST", f"/twirp/livekit.{service}/{method}", json.dumps(body),
                               {"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
            response = connection.getresponse()
            answer = json.loads(response.read())
            if response.status != 200:
                raise RuntimeError(f"{method}: {response.status} {answer}")
            return answer

    def join(self, room, timeout=10):
        """Open a signal connection as a new participant. Returns once the SFU answers with the join response."""
        token = self.token(secrets.token_hex(6), roomJoin=True, room=room)
        with socket.create_connection(("127.0.0.1", self.sfu_port), timeout) as connection:
            connection.settimeout(timeout)
            connection.sendall((
                f"GET /rtc?access_token={token}&protocol=16&auto_subscribe=0 HTTP/1.1\r\nHost: localhost\r\n"
                "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                f"Sec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\n\r\n").encode())
            stream = connection.makefile("rb")
            status = stream.readline().split()
            if status[1] != b"101":
                raise RuntimeError(f"join refused with {status[1].decode()}")
            header = stream.readline()
            while header not in (b"\r\n", b""):
                header = stream.readline()
            # A server frame with data: 0x82 is a final binary frame.
            if stream.read(1) != b"\x82":
                raise RuntimeError("join closed before the join response")

    def media(self):
        """Bytes received by the callers so far, read every fifth of a second."""
        return subprocess.Popen(
            ["docker", "exec", f"{self.id}-meter", "sh", "-c",
             "while cat /sys/class/net/eth0/statistics/rx_bytes; do sleep 0.2; done"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)

    def store_keys(self):
        return self.cli(self.primary(), "HGETALL", "room_node_map").split("\n")


class Watch:
    """Two joins every quarter second and the media the callers receive, from 3 s before the break."""

    def __init__(self, trial, room):
        self.trial, self.room = trial, room
        self.stop = threading.Event()
        self.attempts = {"join the call": [], "start a new call": []}
        self.media = []
        self.reader = trial.media()
        self.threads = [threading.Thread(target=self.sample_media)]
        for kind in self.attempts:
            self.threads.append(threading.Thread(target=self.sample_joins, args=(kind,)))

    def __enter__(self):
        self.began = time.monotonic()
        for thread in self.threads:
            thread.start()
        time.sleep(3)
        self.broke = time.monotonic()
        return self

    def __exit__(self, *_):
        self.stop.set()
        self.reader.kill()
        for thread in self.threads:
            thread.join()

    def sample_joins(self, kind):
        while not self.stop.is_set():
            room = self.room if kind == "join the call" else "new-" + secrets.token_hex(4)
            started = time.monotonic()
            try:
                self.trial.join(room)
                error = None
            except Exception as failure:
                error = str(failure) or type(failure).__name__
            self.attempts[kind].append((started, time.monotonic(), error))
            self.stop.wait(0.25)

    def sample_media(self):
        for line in self.reader.stdout:
            self.media.append((time.monotonic(), int(line)))
        self.reader.wait()

    def report(self):
        result = {}
        for kind, attempts in self.attempts.items():
            after = [a for a in attempts if a[0] >= self.broke]
            failed = [a for a in after if a[2]]
            normal = [a[1] - a[0] for a in attempts if a[1] < self.broke and not a[2]]
            # A join that hangs and then succeeds is an outage for the person waiting too.
            hit = [a for a in after if a[2] or a[1] - a[0] > 1]
            result[kind] = {
                "attempts": len(after), "failed": len(failed), "errors": sorted({a[2] for a in failed}),
                "normal_s": round(statistics.median(normal), 3) if normal else None,
                "slowest_success_s": round(max((a[1] - a[0] for a in after if not a[2]), default=0), 2),
                "affected_from_s": round(hit[0][0] - self.broke, 2) if hit else None,
                "affected_until_s": round(hit[-1][1] - self.broke, 2) if hit else None,
            }
        rates = [((b[1] - a[1]) / (b[0] - a[0]), a[0], b[0]) for a, b in zip(self.media, self.media[1:])]
        usual = statistics.median(rate for rate, *_ in rates)
        longest = silent_since = 0
        for rate, start, end in rates:
            if rate > usual / 10:
                silent_since = 0
            else:
                silent_since = silent_since or start
                longest = max(longest, end - silent_since)
        result["media_to_callers"] = {"kbit_per_s": round(usual * 8 / 1000), "longest_silence_s": round(longest, 2)}
        return result


def failover(trial, room, kind):
    """Take the primary away, wait for a new one, and bring the old one back as its replica."""
    old = trial.primary()
    new = next(pod for pod in STORES if pod != old)
    trial.cli(old, "SET", MARKER, kind)
    network = (trial.id, f"{trial.id}-{old}")
    with Watch(trial, room) as watch:
        if kind == "crash":
            trial.docker("kill", old)
        elif kind == "freeze":
            trial.docker("pause", old)
        elif kind == "unreachable":
            run("docker", "network", "disconnect", "-f", *network)
        else:
            run("docker", "exec", f"{trial.id}-{old}", "sh", STORE_SCRIPT, "step-down")
            trial.docker("stop", old)
        wait_for("a new primary", lambda: trial.role(new) == "master", timeout=90, interval=0.1)
        promoted = time.monotonic() - watch.broke
        wait_for("the sentinels to agree", lambda: trial.primary() == new, timeout=60)
        time.sleep(max(0, AWAY[kind] - (time.monotonic() - watch.broke)))
        if kind == "unreachable":
            run("docker", "network", "connect", "--alias", dns(old), *network)
        else:
            if kind == "freeze":
                trial.docker("kill", old)
            trial.docker("start", old)
        back = time.monotonic()
        wait_for("the old primary to follow", lambda: trial.role(old) == "slave" and trial.ready(old), timeout=120)
        followed = time.monotonic()
        time.sleep(3)
    kept = trial.cli(new, "GET", MARKER) == kind
    trial.wait_ready()
    result = {"kind": kind, "promoted_s": round(promoted, 2), "old_primary_back_s": round(back - watch.broke, 2),
              "old_primary_follows_s": round(followed - watch.broke, 2), "last_write_kept": kept, **watch.report()}
    log(json.dumps(result))
    return result


def restart(trial, room, pods, what):
    """Stop the pods together, as a node restart would, and start them together."""
    before, keys = trial.primary(), trial.store_keys()
    with Watch(trial, room) as watch:
        trial.docker("kill", *pods)
        time.sleep(5)
        trial.docker("start", *pods)
        trial.wait_ready()
        after = wait_for("the sentinels to agree", trial.primary)
        ready = time.monotonic() - watch.broke
        time.sleep(5)
    result = {"kind": what, "primary_before": before, "primary_after": after, "all_ready_s": round(ready, 2),
              "call_still_mapped": room in keys and room in trial.store_keys(), **watch.report()}
    log(json.dumps(result))
    return result


def egress_info(trial, egress):
    return trial.api("ListEgress", "Egress", egress_id=egress)["items"][0]


def finished_egress(trial, egress):
    info = egress_info(trial, egress)
    return None if info["status"] in ("EGRESS_ACTIVE", "EGRESS_ENDING") else info


def trial_run(trial):
    options, report = trial.options, {}
    report["host"] = {"docker": run("docker", "version", "-f", "{{.Server.Version}} {{.Server.Os}}/{{.Server.Arch}}").stdout.strip()}
    report["images"] = {name: getattr(options, f"{name}_image") for name in ("store", "sfu", "recorder")}
    report["down_after_ms"], report["failover_timeout_ms"] = options.down_after_ms, options.failover_timeout_ms

    for image in (*report["images"].values(), options.cli_image):
        if run("docker", "image", "inspect", image, check=False).returncode:
            log(f"pulling {image}")
            run("docker", "pull", "--quiet", image, timeout=3600)

    run("docker", "network", "create", "--label", LABEL, trial.id)
    started = time.monotonic()
    for pod in STORES:
        trial.start_pod(pod, "serve")
    for pod in SENTINELS:
        trial.start_pod(pod, "sentinel")
    trial.wait_ready()
    report["first_start_s"] = round(time.monotonic() - started, 1)
    log(f"store ready, primary {trial.primary()}")
    report["server"] = next(
        line for line in trial.cli(STORES[0], "INFO", "server").splitlines() if line.startswith("valkey_version"))
    report["refused_without_password"] = all("NOAUTH" in trial.cli(pod, "PING", password="") or
                                             "NOAUTH" in trial.cli(pod, "INFO", password="") for pod in (STORES[0], SENTINELS[0]))

    trial.start_sfu("sfu-no-sentinel-password", sentinel_password=False)
    wait_for("the misconfigured SFU to exit", lambda: not trial.running("sfu-no-sentinel-password"), timeout=60)
    logs = run("docker", "logs", f"{trial.id}-sfu-no-sentinel-password")
    report["sfu_without_sentinel_password"] = (logs.stdout + logs.stderr).strip().splitlines()[-1][:300]

    trial.start_sfu()
    trial.sfu_port = wait_for("the SFU port", lambda: trial.port("sfu", 7880))
    wait_for("the SFU to serve", lambda: trial.api("ListRooms") is not None)

    room = "trial-call"
    trial.start("call", "-e", "LIVEKIT_LEGACY_AUTH=1", "-e", "LIVEKIT_URL=http://" + trial.id + "-sfu:7880",
                "-e", f"LIVEKIT_API_KEY={trial.api_key}", "-e", f"LIVEKIT_API_SECRET={trial.api_secret}",
                options.cli_image, "perf", "load-test", "--room", room, "--video-publishers", "2",
                "--audio-publishers", "1", "--subscribers", "2", "--video-resolution", "low", "--duration", "60m")
    # The load tester's image has no shell. Count its traffic from a container on the same network stack.
    trial.start("meter", "--entrypoint", "sleep", options.store_image, "infinity", network=f"container:{trial.id}-call")
    wait_for("media from two cameras and a microphone", lambda: sum(
        len(p.get("tracks", [])) for p in trial.api("ListParticipants", room=room)["participants"]) >= 3)
    report["call_setup"] = {"participants": len(trial.api("ListParticipants", room=room)["participants"]),
                            "room_mapped_to_node_in_store": room in trial.store_keys()}
    log(f"call is up: {report['call_setup']}")

    output = trial.work / "recordings"
    output.mkdir()
    output.chmod(0o777)
    # On the SFU's network stack, so that its unencrypted signalling stays on loopback.
    trial.start("recorder", "--cap-add", "SYS_ADMIN", "--shm-size", "1g", "-v", f"{output}:/out", "-e", "EGRESS_CONFIG_BODY=" + json.dumps({
        "api_key": trial.api_key, "api_secret": trial.api_secret, "ws_url": "ws://127.0.0.1:7880", "insecure": True,
        "redis": {**trial.redis_config(), "password": trial.store_password, "sentinel_password": trial.sentinel_password}}),
                options.recorder_image, network=f"container:{trial.id}-sfu")
    recording = wait_for("the recording to start", lambda: trial.api(
        "StartRoomCompositeEgress", "Egress", room_name=room, layout="grid", file_outputs=[{"filepath": "/out/call.mp4"}]),
        timeout=90, interval=2)["egress_id"]
    wait_for("the recording to run", lambda: egress_info(trial, recording)["status"] == "EGRESS_ACTIVE", timeout=90)
    log(f"recording {recording} is running")
    time.sleep(5)

    report["failovers"] = [failover(trial, room, "crash")]
    report["recording_through_failover"] = egress_info(trial, recording)["status"]
    trial.api("StopEgress", "Egress", egress_id=recording)
    done = wait_for("the recording to finish", lambda: finished_egress(trial, recording), timeout=120)
    trial.docker("stop", "recorder")
    report["recording"] = {"status": done["status"], "error": done.get("error", ""), **played_back(output / "call.mp4")}
    log(f"recording: {report['recording']}")

    for kind in AWAY:
        for _ in range(options.rounds):
            report["failovers"].append(failover(trial, room, kind))
    report["restarts"] = [restart(trial, room, STORES, "both data pods"),
                          restart(trial, room, STORES + SENTINELS, "the whole store")]

    trial.docker("kill", next(pod for pod in STORES if pod != trial.primary()))
    time.sleep(2)
    report["without_a_replica"] = {
        "write": trial.cli(trial.primary(), "SET", MARKER, "alone"),
        "write_with_min_replicas_1": (trial.cli(trial.primary(), "CONFIG", "SET", "min-replicas-to-write", "1"),
                                      time.sleep(12), trial.cli(trial.primary(), "SET", MARKER, "alone"))[2]}
    lines = trial.cli(trial.primary(), "INFO", "everything").splitlines()
    info = {key: value for key, _, value in (line.partition(":") for line in lines if ":" in line)}
    report["primary_load"] = {key: info[key] for key in ("used_memory_peak_human", "used_memory_rss_human", "connected_clients",
                                                         "total_commands_processed", "uptime_in_seconds")}
    participants = trial.api("ListParticipants", room=room)["participants"]
    report["call_at_end"] = {"publishers_still_in_call": sum(bool(p.get("tracks")) for p in participants)}
    call = run("docker", "logs", f"{trial.id}-call")
    report["call_at_end"]["reconnects"] = (call.stdout + call.stderr).lower().count("reconnect")
    report["failed_elections"] = sum(run("docker", "logs", f"{trial.id}-{pod}").stdout.count("-failover-abort")
                                     for pod in SENTINELS)
    return report


def failed_checks(report):
    """The names of the required checks that the report fails. Everything else in it is a measurement."""
    recording, end = report["recording"], report["call_at_end"]
    checks = [
        ("the store and the sentinels refuse a client without a password", report["refused_without_password"]),
        ("an SFU without the sentinel password stops with NOAUTH", "NOAUTH" in report["sfu_without_sentinel_password"]),
        ("the room is mapped to its SFU in the store", report["call_setup"]["room_mapped_to_node_in_store"]),
        *((f"failover {number} ({failover['kind']}): the last write is kept", failover["last_write_kept"])
          for number, failover in enumerate(report["failovers"], 1)),
        ("the recording goes on through a failover", report["recording_through_failover"] == "EGRESS_ACTIVE"),
        ("the recording completes without an error", recording["status"] == "EGRESS_COMPLETE" and not recording["error"]),
        ("the recording can be played back", recording["bytes"] and not recording.get("decode_errors")),
        *((f"restart of {restart['kind']}: the call is still mapped", restart["call_still_mapped"])
          for restart in report["restarts"]),
        ("the store takes writes without a replica", report["without_a_replica"]["write"] == "OK"),
        ("the call goes on to the end without a reconnect", end["publishers_still_in_call"] == 2 and not end["reconnects"]),
    ]
    return [name for name, passed in checks if not passed]


def played_back(path):
    """Decode the whole file, if there is one and ffmpeg is installed."""
    result = {"bytes": path.stat().st_size if path.exists() else 0}
    if not result["bytes"]:
        return result
    try:
        streams = json.loads(run("ffprobe", "-v", "error", "-show_streams", "-show_format", "-of", "json", str(path)).stdout)
        decoded = run("ffmpeg", "-v", "error", "-i", str(path), "-f", "null", "-", check=False, timeout=600)
        result |= {"seconds": round(float(streams["format"]["duration"]), 1),
                   "codecs": [s["codec_name"] for s in streams["streams"]],
                   "decode_errors": decoded.stderr.strip().splitlines()[:3]}
    except FileNotFoundError:
        log("ffmpeg is not installed, so the recording is not decoded")
    except RuntimeError as error:
        result["decode_errors"] = [str(error)]
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--store-image", default=chart_image("store.image"), help="default: the chart's")
    parser.add_argument("--sfu-image", default=chart_image("image"), help="default: the chart's")
    parser.add_argument("--recorder-image", default=EGRESS, help="default: %(default)s")
    parser.add_argument("--cli-image", default=CLI)
    parser.add_argument("--down-after-ms", type=int, default=5000)
    parser.add_argument("--failover-timeout-ms", type=int, default=5000)
    parser.add_argument("--rounds", type=int, default=3, help="failovers of each kind (default 3)")
    parser.add_argument("--keep", action="store_true", help="leave everything running, and the recording, to look at it")
    options = parser.parse_args()
    # Python stops at these without running the cleanup below.
    for stop in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(stop, lambda number, _: sys.exit(128 + number))
    with tempfile.TemporaryDirectory(prefix="store-trial-", delete=not options.keep) as work:
        trial = Trial(options, Path(work).resolve())
        try:
            report = trial_run(trial)
            print(json.dumps(report, indent=2))
        finally:
            if options.keep:
                log(f"kept: containers, volumes and the network named {trial.id}*, and the files in {trial.work}")
            else:
                trial.cleanup()
    failed = failed_checks(report)
    for name in failed:
        log(f"FAILED: {name}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
