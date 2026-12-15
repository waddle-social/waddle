// This job runs without installing workspace dependencies or building artifacts.
import { appendFileSync, existsSync, lstatSync, readFileSync } from "node:fs";
import { basename, dirname, extname, join } from "node:path";

function run(args: string[], quiet = false): string {
  const result = Bun.spawnSync(args, { stdout: quiet ? "pipe" : "inherit", stderr: "inherit" });
  if (result.exitCode !== 0) throw new Error(`${args[0]} failed (${result.exitCode})`);
  return result.stdout?.toString() ?? "";
}

function rustEdition(path: string): string | undefined {
  // Read the crate and workspace manifests without resolving or downloading dependencies.
  let inherited = false;
  for (let dir = dirname(path); ; dir = dirname(dir)) {
    const manifest = join(dir, "Cargo.toml");
    if (existsSync(manifest)) {
      const cargo = Bun.TOML.parse(readFileSync(manifest, "utf8"));
      if (!inherited && cargo.package) {
        const edition = cargo.package.edition;
        if (!edition?.workspace) return edition ?? "2015";
        inherited = true;
      }
      if (inherited && cargo.workspace) return cargo.workspace.package?.edition ?? "2015";
    }
    if (dir === ".") return undefined;
  }
}

const [eventBase, head, prHead, outputFile] = Bun.argv.slice(2);
if (![eventBase, head, ...(prHead ? [prHead] : [])].every(sha => /^[0-9a-f]{40}$/.test(sha ?? ""))) throw new Error("Expected full base and candidate commit IDs");
if (run(["git", "rev-parse", "HEAD"], true).trim() !== head) throw new Error("Checkout differs from the event candidate");
let base = eventBase;
if (prHead) {
  // GitHub can refresh the synthetic merge after the event records the target branch.
  const [, targetParent, sourceParent] = run(["git", "rev-list", "--parents", "-n", "1", head], true).trim().split(" ");
  if (sourceParent !== prHead) throw new Error("Synthetic merge does not contain the event PR head as its second parent");
  base = targetParent;
}
run(["git", "merge-base", "--is-ancestor", base, head]);
run(["git", "diff", "--check", base, head]);
const paths = run(["git", "diff", "--no-renames", "--name-only", "-z", base, head], true).split("\0").filter(Boolean);
const affected = (...patterns: string[]) => patterns.some(pattern => paths.some(path => new Bun.Glob(pattern).match(path)));
const cloud = "infrastructure/waddle.cloud";
const chart = `${cloud}/charts/livekit-sfu`;
const chartChanged = paths.some(path => path.startsWith(`${chart}/`));
if (chartChanged) {
  const version = (revision: string) => {
    const value = Bun.YAML.parse(run(["git", "show", `${revision}:${chart}/Chart.yaml`], true)).version;
    if (typeof value !== "string") throw new Error("Missing LiveKit chart version");
    return value;
  };
  const before = version(base);
  const after = version(head);
  if (Bun.semver.order(after, before) <= 0) {
    throw new Error(`LiveKit chart changed. Bump ${chart}/Chart.yaml above ${before} (found ${after}).`);
  }
}
// Use the same candidate diff as the source checks, including deleted and renamed inputs.
// Only the top-level smoke invocation receives the step output path.
if (outputFile) {
  const drift = paths.some(path => path.endsWith(".cue")) || affected(
    "cue.mod/**", "cuenv.lock", "flake.nix", "flake.lock", ".github/workflows/**", "ci/**",
    "scripts/integration-ci*", "scripts/sync-*.sh", "scripts/pr-smoke.ts",
    "scripts/test_cuenv_bootstrap.py", "scripts/test_integration_ci_project.py",
  );
  appendFileSync(outputFile, `ci_drift=${drift}\n`);
  if (chartChanged || affected(
    `${cloud}/cmd/livekit_*.go`, `${cloud}/cmd/gitops_test_helpers_test.go`,
    `${cloud}/cmd/testdata/livekit-sfu/**`, `${cloud}/go.mod`, `${cloud}/go.sum`,
    `${cloud}/gitops/livekit-sfu/**`, `${cloud}/gitops/external-secrets/**`,
    `${cloud}/scripts/*livekit_chart*`, `${cloud}/env.cue`,
  )) appendFileSync(outputFile, "livekit_chart=true\n");
}
let checked = 0;
for (const path of paths) {
  if (!lstatSync(path, { throwIfNoEntry: false })?.isFile()) continue;
  const ext = extname(path);
  try {
    if (/\.[cm]?[jt]sx?$/.test(path) && !path.endsWith(".d.ts")) {
      const loader = ext.replace(/^[.][cm]?/, "") as "ts" | "tsx" | "js" | "jsx";
      new Bun.Transpiler({ loader }).transformSync(readFileSync(path, "utf8"));
    } else if (path.endsWith(".toml") || path === "cuenv.lock" || basename(path) === "Cargo.lock") {
      Bun.TOML.parse(readFileSync(path, "utf8"));
    } else if (path.endsWith(".json") || path.endsWith(".jsonc") || path === "bun.lock") {
      const jsonc = path.endsWith(".jsonc") || path === "bun.lock" || /^tsconfig(?:\..+)?\.json$/.test(basename(path));
      const source = readFileSync(path, "utf8");
      if (jsonc) Bun.JSONC.parse(source);
      else JSON.parse(source);
    } else if (path.startsWith(".github/workflows/") && /\.ya?ml$/.test(path)) {
      Bun.YAML.parse(readFileSync(path, "utf8"));
    } else if (ext === ".sh") {
      run(["bash", "-n", "--", path]);
    } else if (ext === ".py") {
      run(["python3", "-c", "import ast, sys, tokenize; p = sys.argv[1]; ast.parse(tokenize.open(p).read(), p)", path]);
    } else if (ext === ".rs" && !path.startsWith("server/vendor/")) {
      // Parse the edited module in isolation. The queue checks workspace formatting and compiles it.
      const edition = rustEdition(path);
      if (!edition) continue;
      run(["rustfmt", "--edition", edition, "--config", "skip_children=true", "--emit", "stdout", "--", path], true);
    } else continue;
    checked++;
  } catch (error) {
    throw new Error(`Source check failed for ${path}`, { cause: error });
  }
}
console.log(`Checked the diff for ${paths.length} changed paths and parsed ${checked} source files.`);

if (affected("apps/apple/**", "apps/android/**", "chat/**", "server/crates/waddle-xmpp-client*/**", "server/crates/waddle-xmpp-core/**", "scripts/*telemetry*")) {
  run(["bash", "scripts/check-native-remote-telemetry.sh", "--all"]);
}
if (affected("design/**", "scripts/design-tokens/**", "scripts/generate-design-tokens.mjs")) {
  run([process.execPath, "test", "scripts/design-tokens"]);
}
if (affected("chat/scripts/build-xmpp-wasm.mjs", "chat/env.cue", "chat/package.json", "chat/tests/wasm-ui-build-contract.test.ts")) {
  run([process.execPath, "test", "chat/tests/wasm-ui-build-contract.test.ts"]);
}
if (affected(".github/workflows/**", "scripts/integration-ci*", "scripts/pr-smoke.ts", "ci/rust-tests/**")) {
  run([process.execPath, "scripts/integration-ci.ts", "--check"]);
  run([process.execPath, "test", "scripts/integration-ci.test.ts"]);
}

if (affected(
  "renovate.json", ".github/workflows/livekit-renovate.yml", "scripts/livekit-renovate.test.ts",
  "scripts/sync-livekit-*.ts", "apps/apple/project.yml", "apps/apple/Waddle.xcodeproj/**/Package.resolved",
  "infrastructure/waddle.cloud/gitops/livekit-sfu/helmrelease.yaml",
)) {
  run([process.execPath, "test", "scripts/livekit-renovate.test.ts"]);
}

if (affected("infrastructure/github/**")) {
  run(["python3", "-B", "-m", "unittest", "discover", "-s", "infrastructure/github", "-p", "test_*.py"]);
}
