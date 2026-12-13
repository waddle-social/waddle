#!/usr/bin/env python3
"""Check the generated main-workflow publish and runner-selection contract."""

import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ".github/workflows/waddle-server-default.yml"
RUNNER = "namespace-profile-linux-x86;container.privileged=true"
# All six gates run immediately in parallel on the privileged profile runner.
PUBLISH_GATES = {
    "mainChecks",
    "mainClippy",
    "mainTest",
    "mainDoctest",
    "mainBuildImageStream",
    "mainBuildExtensionModules",
}
PUBLISH = "publishContainerImage"
# waddle-next follows the image publishContainerImage pushed.
NEXT_PUBLISH = "publishWaddleNextServerImage"
# The short gates that share the mainChecks job.
BATCHED_CHECKS = [
    "nixFmt",
    "checkCiDrift",
    "checkAlertRules",
    "checkXmppClientFfiBindings",
    "renderDeployment",
    "ciHelperContracts",
]
# Each main-only gate runs the command of the task pull requests run.
ALIASES = {
    "mainClippy": "nixClippy",
    "mainTest": "nixDefaultTest",
    "mainDoctest": "nixDoctest",
    "mainBuildImageStream": "nixBuildImageStream",
    "mainBuildExtensionModules": "nixBuildExtensionModules",
}
SHARDS = ["timeout", "--kill-after=2m", "55m", "bash", "scripts/run-nextest-shards.sh"]


def cue_export(*arguments):
    result = subprocess.run(
        ["cue", "export", *arguments, "--out", "json"],
        cwd=ROOT,
        check=True,
        text=True,
        capture_output=True,
    )
    return json.loads(result.stdout)


def needs(job):
    value = job.get("needs", [])
    if isinstance(value, str):
        return {value}
    if isinstance(value, list) and all(isinstance(item, str) for item in value):
        return set(value)
    raise ValueError("job needs must be a string or a list of strings")


def run_batch(script, failing=()):
    """Run the mainChecks script against a stub cuenv; return (status, calls)."""
    with tempfile.TemporaryDirectory() as directory:
        calls = Path(directory) / "calls"
        calls.touch()
        stub = Path(directory) / "cuenv"
        stub.write_text(
            "#!/usr/bin/env bash\n"
            'test "$1" = task || exit 64\n'
            'echo "$2" >> "$CALLS"\n'
            'case " $FAILING " in *" $2 "*) exit 1 ;; esac\n'
        )
        stub.chmod(0o755)
        environment = dict(os.environ)
        environment["PATH"] = f"{directory}{os.pathsep}{environment['PATH']}"
        environment["CALLS"] = str(calls)
        environment["FAILING"] = " ".join(failing)
        result = subprocess.run(
            ["bash", *script], env=environment, capture_output=True, text=True, check=False
        )
        return result.returncode, calls.read_text().split()


def validate(workflow, tasks, helper_script):
    def require(condition, message):
        if not condition:
            raise ValueError(message)

    events = workflow.get("on", {})
    push = events.get("push", {})
    require(push.get("branches") == ["main"], "main push trigger changed")
    require("workflow_dispatch" in events, "manual trigger missing")
    require("paths-ignore" not in push, "main push adds path exclusions")
    paths = set(push.get("paths", []))
    require(
        {
            ".github/workflows/waddle-server-default.yml",
            "server/env.cue",
            "server/.config/required-cluster-tests.txt",
            "server/crates/**",
            "server/scripts/**",
            "flake.nix",
            "flake.lock",
        }.issubset(paths),
        "main push paths omit publish-gate inputs",
    )
    concurrency = workflow.get("concurrency", {})
    require(
        concurrency.get("group") == "${{ github.workflow }}-${{ github.head_ref || github.ref }}"
        and concurrency.get("cancel-in-progress") is False,
        "main must finish the active publish run and coalesce pending pushes",
    )

    def command(name):
        task = tasks.get(name, {})
        return [task.get("command"), *task.get("args", [])]

    jobs = workflow.get("jobs", {})
    require(set(jobs) == PUBLISH_GATES | {PUBLISH, NEXT_PUBLISH}, "unexpected job inventory")
    for name in PUBLISH_GATES:
        require(not needs(jobs[name]), f"gate unexpectedly has dependencies: {name}")
    require(
        needs(jobs[PUBLISH]) == PUBLISH_GATES,
        "publication must directly require every gate",
    )
    require(
        needs(jobs[NEXT_PUBLISH]) == {PUBLISH},
        "waddle-next must follow the published image",
    )
    for name, job in jobs.items():
        require(job.get("runs-on") == RUNNER, f"unexpected runner selector: {name}")
        require("if" not in job, f"conditional can bypass dependency success: {name}")
        require(not job.get("continue-on-error", False), f"job tolerates errors: {name}")
        steps = job.get("steps", [])
        checkout = [step for step in steps if step.get("name") == "Checkout"]
        require(len(checkout) == 1, f"checkout missing or duplicated: {name}")
        require(
            checkout[0].get("uses", "").startswith("actions/checkout@")
            and "ref" not in checkout[0].get("with", {})
            and "if" not in checkout[0]
            and not checkout[0].get("continue-on-error", False),
            f"checkout can skip or select a different revision: {name}",
        )
        task_steps = [step for step in steps if step.get("name") == name]
        require(len(task_steps) == 1, f"task step missing or duplicated: {name}")
        step = task_steps[0]
        # cuenv emits a task whose command is nix as that command line.
        expected = (
            " ".join(command(name))
            if tasks.get(name, {}).get("command") == "nix"
            else f"cuenv task {name} --skip-dependencies"
        )
        require(
            step.get("run") == expected
            and step.get("working-directory") == "server"
            and "if" not in step
            and not step.get("continue-on-error", False),
            f"task step can skip or tolerate failure: {name}",
        )
    for name in (PUBLISH, NEXT_PUBLISH):
        require(
            jobs[name].get("permissions", {}).get("packages") == "write",
            f"publication cannot push: {name}",
        )
    require(
        any(
            "python3 scripts/operator_rollout_gate.py" in argument
            for argument in tasks.get(NEXT_PUBLISH, {}).get("args", [])
        ),
        "waddle-next publication no longer waits for the operator",
    )

    require(
        command("ciHelperContracts") == ["bash", "scripts/check-ci-helper-contracts.sh"]
        and tasks["ciHelperContracts"].get("hermetic") is False,
        "helper task no longer runs the uncached contracts",
    )
    require(
        command("nixTestShards") == SHARDS and tasks["nixTestShards"].get("hermetic") is False,
        "shard task no longer runs the bounded shard lane",
    )
    require(
        command("nixDefaultTest")[-1] == "../#checks.x86_64-linux.waddle-server-default-test",
        "main must run the default-feature test suite",
    )
    require(
        command("nixTestLocal")
        == [
            "bash",
            "-euo",
            "pipefail",
            "-c",
            "bash scripts/check-ci-helper-contracts.sh && exec " + " ".join(SHARDS),
        ]
        and tasks["nixTestLocal"].get("hermetic") is False,
        "test task no longer runs the helper contracts and then the bounded shard lane",
    )
    for alias, source in ALIASES.items():
        require(
            command(alias) == command(source)
            and tasks[alias].get("hermetic") is tasks[source].get("hermetic"),
            f"main gate no longer runs its source task: {alias}",
        )
    batch = tasks.get("mainChecks", {})
    require(
        batch.get("command") == "bash" and batch.get("hermetic") is False,
        "batched checks no longer run uncached in the checkout",
    )
    status, calls = run_batch(batch.get("args", []))
    require(status == 0 and calls == BATCHED_CHECKS, "batched checks changed")
    for check in BATCHED_CHECKS:
        status, calls = run_batch(batch["args"], failing=[check])
        require(
            status != 0 and calls == BATCHED_CHECKS,
            f"batched checks tolerate or stop at a failure: {check}",
        )
    drift_task = tasks.get("checkCiDrift", {})
    require(
        drift_task.get("command") == "bash"
        and any(
            "python3 server/scripts/test_default_publish_graph.py" in argument
            for argument in drift_task.get("args", [])
        ),
        "direct drift gate no longer runs the graph contract",
    )
    helper_lines = {line.strip() for line in helper_script.splitlines()}
    require(
        "python3 scripts/test_default_publish_graph.py" in helper_lines
        and "(cd .. && nix develop --no-write-lock-file --command python3 server/scripts/test_default_publish_graph.py)" in helper_lines,
        "direct helper gate no longer runs the graph contract with pinned CUE",
    )


class PublishGraphTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        version = subprocess.run(["cue", "version"], check=True, text=True, capture_output=True)
        if "CUE language version v0.18.0" not in version.stdout.splitlines():
            raise RuntimeError("the publish graph requires CUE 0.18.0")
        cls.workflow = cue_export(WORKFLOW)
        cls.tasks = cue_export("./server", "-e", "tasks")
        cls.helper_script = (ROOT / "server/scripts/check-ci-helper-contracts.sh").read_text()

    def check(self, workflow=None, tasks=None, helper_script=None):
        validate(
            self.workflow if workflow is None else workflow,
            self.tasks if tasks is None else tasks,
            self.helper_script if helper_script is None else helper_script,
        )

    def test_generated_workflow_preserves_the_contract(self):
        self.check()

    def test_new_push_cannot_cancel_an_active_publish_run(self):
        workflow = copy.deepcopy(self.workflow)
        workflow["concurrency"]["cancel-in-progress"] = True
        with self.assertRaisesRegex(ValueError, "finish the active publish run"):
            self.check(workflow=workflow)

    def test_missing_or_added_dependency_is_rejected(self):
        for source, target, add in (
            ("mainTest", "mainChecks", True),
            ("publishContainerImage", "mainChecks", False),
            ("publishContainerImage", "mainClippy", False),
            ("publishContainerImage", "mainTest", False),
            ("publishContainerImage", "nixTestLocal", True),
            ("publishWaddleNextServerImage", "publishContainerImage", False),
            ("publishWaddleNextServerImage", "mainTest", True),
            ("mainChecks", "nixTestLocal", True),
        ):
            with self.subTest(source=source, target=target, add=add):
                workflow = copy.deepcopy(self.workflow)
                raw = workflow["jobs"][source].get("needs", [])
                dependencies = [raw] if isinstance(raw, str) else list(raw)
                if add:
                    dependencies.append(target)
                else:
                    dependencies.remove(target)
                workflow["jobs"][source]["needs"] = dependencies
                with self.assertRaises(ValueError):
                    self.check(workflow=workflow)

    def test_added_or_removed_job_is_rejected(self):
        for extra in ("fmt", "nixTestLocal"):
            with self.subTest(extra=extra):
                workflow = copy.deepcopy(self.workflow)
                workflow["jobs"][extra] = copy.deepcopy(workflow["jobs"]["mainTest"])
                with self.assertRaises(ValueError):
                    self.check(workflow=workflow)
        workflow = copy.deepcopy(self.workflow)
        del workflow["jobs"]["mainChecks"]
        workflow["jobs"]["publishContainerImage"]["needs"].remove("mainChecks")
        with self.assertRaises(ValueError):
            self.check(workflow=workflow)

    def test_permissive_conditions_and_error_tolerance_are_rejected(self):
        for name in ("mainChecks", "mainClippy", "mainTest", "publishContainerImage", "publishWaddleNextServerImage"):
            for field, value in (("if", "${{ always() }}"), ("continue-on-error", True)):
                with self.subTest(name=name, field=field):
                    workflow = copy.deepcopy(self.workflow)
                    workflow["jobs"][name][field] = value
                    with self.assertRaises(ValueError):
                        self.check(workflow=workflow)
            with self.subTest(name=name, field="step"):
                workflow = copy.deepcopy(self.workflow)
                step = next(s for s in workflow["jobs"][name]["steps"] if s.get("name") == name)
                step["continue-on-error"] = True
                with self.assertRaises(ValueError):
                    self.check(workflow=workflow)

    def test_changed_runner_or_test_command_is_rejected(self):
        workflow = copy.deepcopy(self.workflow)
        workflow["jobs"]["mainTest"]["runs-on"] = "ubuntu-24.04"
        with self.assertRaises(ValueError):
            self.check(workflow=workflow)
        for task, argument in (("nixTestLocal", "scripts/other.sh"), ("nixTestShards", "scripts/other.sh")):
            tasks = copy.deepcopy(self.tasks)
            tasks[task]["args"][-1] = argument
            with self.assertRaises(ValueError):
                self.check(tasks=tasks)
        tasks = copy.deepcopy(self.tasks)
        tasks["nixTestLocal"]["args"][-1] = " ".join(SHARDS)
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)
        tasks = copy.deepcopy(self.tasks)
        tasks["mainTest"]["args"] = tasks["mainClippy"]["args"]
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)

    def test_batched_checks_that_drop_or_tolerate_a_check_are_rejected(self):
        tasks = copy.deepcopy(self.tasks)
        tasks["mainChecks"]["args"][-1] = tasks["mainChecks"]["args"][-1].replace(" checkAlertRules", "")
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)
        tasks = copy.deepcopy(self.tasks)
        tasks["mainChecks"]["args"][-1] = tasks["mainChecks"]["args"][-1].replace("exit 1", "exit 0")
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)
        tasks = copy.deepcopy(self.tasks)
        tasks["mainChecks"]["args"][-1] = tasks["mainChecks"]["args"][-1].replace(
            '|| failed+=("${check}")', "|| exit 1"
        )
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)

    def test_waddle_next_publication_without_the_operator_gate_is_rejected(self):
        tasks = copy.deepcopy(self.tasks)
        tasks[NEXT_PUBLISH]["args"] = [
            argument.replace("operator_rollout_gate.py", "other.py")
            for argument in tasks[NEXT_PUBLISH]["args"]
        ]
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)

    def test_extension_uploads_overlap_and_fail_closed(self):
        # Execute the exported task from the observer fetch onward, without
        # credentials. Every fake push waits for the other three to begin.
        script = self.tasks[PUBLISH]["args"][-1]
        options = script.splitlines()[0]
        uploads = script[script.index('jev_judgments_digest='):]
        stubs = r"""
SHORT_SHA=abc
placeholder_digest="$(printf 'sha256:%064d' 0)"
python3() { printf 'sha256:%064d\n' 5; }
cue() { printf '%s\n' "$@" > exported; }
oras() {
  local ref name n
  case "$1" in
    push) ref="$4" ;;
    resolve) ref="$2" ;;
    *) return 2 ;;
  esac
  name="${ref##*/}"
  name="${name%:sha-abc}"
  case "$name" in
    link-board) n=1 ;;
    ai-chatbot) n=2 ;;
    decision-polls) n=3 ;;
    github) n=4 ;;
    *) return 2 ;;
  esac
  if [[ "$1" = push ]]; then
    [[ "$5" = "target/wasm32-wasip2/release/${name//-/_}.wasm:application/wasm" ]] || return 2
    touch "started-$name"
    for i in {1..200}; do
      started=(started-*)
      if (( ${#started[@]} == 4 )); then break; fi
      sleep 0.01
    done
    (( ${#started[@]} == 4 )) || return 3
    [[ "$failure:$name" != push:link-board ]]
    return
  fi
  case "$failure:$name" in
    resolve:ai-chatbot) return 4 ;;
    zero:decision-polls) n=0 ;;
    malformed:github) echo bad; return ;;
  esac
  printf 'sha256:%064d\n' "$n"
}
"""
        for failure in ("", "push", "resolve", "zero", "malformed", "legacy"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "target/digests").mkdir(parents=True)
                server = root / "server"
                wasm = server / "target/wasm32-wasip2/release"
                wasm.mkdir(parents=True)
                for name in ("link_board", "ai_chatbot", "decision_polls", "github"):
                    legacy = failure == "legacy" and name == "ai_chatbot"
                    (wasm / f"{name}.wasm").write_bytes(b"OPENAI_API_KEY" if legacy else b"guest")
                result = subprocess.run(
                    ["bash", "-c", options + stubs + uploads],
                    cwd=server, env={"failure": failure, "PATH": os.environ["PATH"]},
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(len(list(server.glob("started-*"))), 0 if failure == "legacy" else 4)
                exported = server / "exported"
                if failure:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(exported.exists())
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    tags = exported.read_text().splitlines()
                    names = ("linkBoard", "aiChatbot", "decisionPolls", "github", "jevJudgments")
                    for i, name in enumerate(names, 1):
                        self.assertIn(f"{name}Digest=sha256:{i:064d}", tags)

    def test_legacy_publication_runs_only_for_exact_main_branch(self):
        with tempfile.TemporaryDirectory() as directory:
            for executable in ("docker", "oras", "helm", "nix", "git"):
                stub = Path(directory) / executable
                stub.write_text("#!/bin/sh\nexit 71\n")
                stub.chmod(0o755)
            environment = dict(os.environ)
            environment.update(
                PATH=f"{directory}{os.pathsep}{environment['PATH']}",
                CI_GITHUB_TOKEN="fixture-token",
                CI_GITHUB_ACTOR="fixture-actor",
                CUENV_ARCH="amd64",
            )
            for kind, ref, expected in (
                ("branch", "main", 71),
                ("branch", "Main", 0),
                ("branch", "feature/example", 0),
                ("tag", "waddle-server-v1.0.0", 0),
            ):
                with self.subTest(kind=kind, ref=ref):
                    result = subprocess.run(
                        ["bash", *self.tasks[PUBLISH]["args"]],
                        cwd=directory,
                        env={**environment, "CI_GITHUB_REF_TYPE": kind, "CI_GITHUB_REF_NAME": ref},
                        capture_output=True,
                        check=False,
                    )
                    self.assertEqual(result.returncode, expected, result.stderr.decode())

    def test_removing_either_contract_invocation_is_rejected(self):
        tasks = copy.deepcopy(self.tasks)
        tasks["checkCiDrift"]["args"] = [
            argument.replace("test_default_publish_graph.py", "other.py")
            for argument in tasks["checkCiDrift"]["args"]
        ]
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)
        with self.assertRaises(ValueError):
            self.check(helper_script=self.helper_script.replace("test_default_publish_graph", "other"))


if __name__ == "__main__":
    unittest.main()
