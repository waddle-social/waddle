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
PRIVILEGED_RUNNER = "namespace-profile-linux-x86;container.privileged=true"
FREE_RUNNER = "ubuntu-24.04"
WARM_DEPS = "warmServerDeps"
WARM_DEPENDENTS = {"mainClippy", "mainTest", "mainDoctest"}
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
EXPECTED_RUNNERS = {
    WARM_DEPS: PRIVILEGED_RUNNER,
    "mainChecks": FREE_RUNNER,
    "mainClippy": PRIVILEGED_RUNNER,
    "mainTest": PRIVILEGED_RUNNER,
    "mainDoctest": FREE_RUNNER,
    "mainBuildImageStream": PRIVILEGED_RUNNER,
    "mainBuildExtensionModules": FREE_RUNNER,
    PUBLISH: PRIVILEGED_RUNNER,
    NEXT_PUBLISH: PRIVILEGED_RUNNER,
}
SANDBOX_FLAGS = ["--option", "sandbox", "true", "--option", "sandbox-fallback", "false"]
SANDBOXED_NIX_TASKS = ("nixClippy", "nixDoctest", "nixDefaultTest", "nixBuildImageStream")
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


def has_subsequence(items, target):
    width = len(target)
    return any(items[i : i + width] == target for i in range(len(items) - width + 1))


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
    require(
        set(jobs) == {WARM_DEPS} | PUBLISH_GATES | {PUBLISH, NEXT_PUBLISH},
        "unexpected job inventory",
    )
    require(not needs(jobs[WARM_DEPS]), f"{WARM_DEPS} unexpectedly has dependencies")
    for name in PUBLISH_GATES:
        expected_needs = {WARM_DEPS} if name in WARM_DEPENDENTS else set()
        require(
            needs(jobs[name]) == expected_needs,
            f"unexpected gate dependencies for {name}: {needs(jobs[name])}",
        )
    require(
        needs(jobs[PUBLISH]) == PUBLISH_GATES,
        "publication must directly require every gate",
    )
    require(
        needs(jobs[NEXT_PUBLISH]) == {PUBLISH},
        "waddle-next must follow the published image",
    )
    for name, job in jobs.items():
        require(job.get("runs-on") == EXPECTED_RUNNERS.get(name), f"unexpected runner selector: {name}")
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
        cachix = [step for step in steps if step.get("uses", "").startswith("cachix/cachix-action@")]
        require(len(cachix) == 1, f"cachix setup missing or duplicated: {name}")
        require(
            "if" not in cachix[0] and not cachix[0].get("continue-on-error", False),
            f"cachix setup can skip or tolerate failure: {name}",
        )
        task_steps = [step for step in steps if step.get("name") == name]
        require(len(task_steps) == 1, f"task step missing or duplicated: {name}")
        step = task_steps[0]
        task = tasks.get(name, {})
        is_direct = (
            task.get("command") == "nix"
            or task.get("ci", {}).get("github", {}).get("execution") == "direct"
        )
        expected = (
            " ".join(command(name))
            if is_direct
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

    warm = tasks.get(WARM_DEPS, {})
    require(
        command(WARM_DEPS) == ["bash", "scripts/warm-server-deps.sh"]
        and warm.get("hermetic") is False
        and warm.get("ci", {}).get("github", {}).get("execution") == "direct",
        "warmServerDeps no longer runs the direct Cachix check-deps warmup script",
    )
    for task_name in SANDBOXED_NIX_TASKS:
        require(
            has_subsequence(tasks.get(task_name, {}).get("args", []), SANDBOX_FLAGS),
            f"task no longer enforces Nix sandboxing: {task_name}",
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
            ("mainClippy", WARM_DEPS, False),
            ("mainTest", WARM_DEPS, False),
            ("mainDoctest", WARM_DEPS, False),
            ("mainChecks", WARM_DEPS, True),
            (WARM_DEPS, "mainChecks", True),
            ("publishContainerImage", "mainChecks", False),
            ("publishContainerImage", "mainClippy", False),
            ("publishContainerImage", "mainTest", False),
            ("publishContainerImage", WARM_DEPS, True),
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
        workflow = copy.deepcopy(self.workflow)
        del workflow["jobs"][WARM_DEPS]
        for dependent in WARM_DEPENDENTS:
            workflow["jobs"][dependent]["needs"].remove(WARM_DEPS)
        with self.assertRaises(ValueError):
            self.check(workflow=workflow)

    def test_permissive_conditions_and_error_tolerance_are_rejected(self):
        for name in (WARM_DEPS, "mainChecks", "mainClippy", "mainTest", "mainDoctest", "publishContainerImage", "publishWaddleNextServerImage"):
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
        for field, value in (("if", "false"), ("continue-on-error", True)):
            with self.subTest(name=WARM_DEPS, field=f"cachix-{field}"):
                workflow = copy.deepcopy(self.workflow)
                cachix = next(s for s in workflow["jobs"][WARM_DEPS]["steps"] if s.get("name") == "Setup Cachix")
                cachix[field] = value
                with self.assertRaises(ValueError):
                    self.check(workflow=workflow)

    def test_changed_runner_or_test_command_is_rejected(self):
        for job_name, bad_runner in (
            ("mainTest", FREE_RUNNER),
            (WARM_DEPS, FREE_RUNNER),
            ("mainChecks", PRIVILEGED_RUNNER),
            ("mainDoctest", PRIVILEGED_RUNNER),
        ):
            with self.subTest(job=job_name, runner=bad_runner):
                workflow = copy.deepcopy(self.workflow)
                workflow["jobs"][job_name]["runs-on"] = bad_runner
                with self.assertRaises(ValueError):
                    self.check(workflow=workflow)
        for task_name in SANDBOXED_NIX_TASKS:
            with self.subTest(task=task_name):
                tasks = copy.deepcopy(self.tasks)
                tasks[task_name]["args"] = ["build", tasks[task_name]["args"][-1]]
                with self.assertRaises(ValueError):
                    self.check(tasks=tasks)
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
        tasks = copy.deepcopy(self.tasks)
        tasks[WARM_DEPS]["args"] = ["scripts/other.sh"]
        with self.assertRaises(ValueError):
            self.check(tasks=tasks)

    def test_warm_server_deps_script_probes_cache_before_building(self):
        script = ROOT / "server/scripts/warm-server-deps.sh"
        store_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-waddle-server-deps-0.1.0"
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            calls = tmp / "calls"
            nix_stub = tmp / "nix"
            nix_stub.write_text(
                "#!/usr/bin/env bash\n"
                'printf "nix %s\\n" "$*" >> "$CALLS"\n'
                'if [[ "$1" == "eval" ]]; then\n'
                '  printf "%s\\n" "$FAKE_EVAL_OUT"\n'
                "fi\n"
            )
            nix_stub.chmod(0o755)
            curl_stub = tmp / "curl"
            curl_stub.write_text(
                "#!/usr/bin/env bash\n"
                'printf "curl %s\\n" "$*" >> "$CALLS"\n'
                'exit "${FAKE_CURL_STATUS:-0}"\n'
            )
            curl_stub.chmod(0o755)

            def run_script(fake_eval, fake_curl):
                calls.write_text("")
                env = dict(os.environ)
                env["PATH"] = f"{directory}{os.pathsep}{env['PATH']}"
                env["CALLS"] = str(calls)
                env["FAKE_EVAL_OUT"] = fake_eval
                env["FAKE_CURL_STATUS"] = str(fake_curl)
                result = subprocess.run(
                    ["bash", str(script)],
                    cwd=ROOT / "server",
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                return result, calls.read_text().splitlines()

            result, trace = run_script(store_path, 0)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(2, len(trace), trace)
            self.assertIn("eval --raw", trace[0])
            self.assertIn("0123456789abcdfghijklmnpqrsvwxyz.narinfo", trace[1])

            result, trace = run_script(store_path, 22)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(3, len(trace), trace)
            self.assertIn(
                "build --print-build-logs --print-out-paths --option sandbox true --option sandbox-fallback false",
                trace[2],
            )

            result, trace = run_script("/tmp/not-a-nix-store-path", 0)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(1, len(trace), trace)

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
