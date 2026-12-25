import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const infra = "infrastructure/waddle.cloud";
const chart = infra + "/charts/livekit-sfu";
const release = infra + "/gitops/livekit-sfu/helmrelease.yaml";
const yaml = (source: string) => Bun.YAML.parse(source) as Record<string, any>;
const read = (file: string) => readFileSync(file, "utf8");
const config = JSON.parse(read("renovate.json"));
const manager = config.customManagers[0];

test("the scheduled runner allows just the generators that ship chart and Swift artifacts", () => {
  const workflow = yaml(read(".github/workflows/livekit-renovate.yml"));
  const { steps } = workflow.jobs.renovate;
  const allowed = steps.at(-1).env.RENOVATE_ALLOWED_COMMANDS.split(",").map((pattern: string) => new RegExp(pattern));
  const tasks = config.packageRules.flatMap((rule: any) => rule.postUpgradeTasks ?? []);
  expect(tasks).toHaveLength(2);
  for (const task of tasks) {
    expect(task.executionMode).toBe("branch");
    for (const command of task.commands) {
      expect(allowed.some((regex: RegExp) => regex.test(command))).toBe(true);
      expect(allowed.some((regex: RegExp) => regex.test(command + " --extra"))).toBe(false);
    }
  }
  const outputs = tasks.flatMap((task: any) => task.fileFilters);
  expect(outputs).toContain(chart + "/Chart.yaml");
  expect(outputs).toContain("apps/apple/Waddle.xcodeproj/project.pbxproj");
  expect(outputs).toContain("apps/apple/Waddle.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved");
});

const digest = "@sha256:" + "a".repeat(64);
test.each([["v99.0.1", ""], ["v99.0.1", digest], ["latest", digest]])("an SFU bump updates chart metadata without moving the deployment selector, and only for a version pinned by digest (%s%s)", (next, digest) => {
  const dir = mkdtempSync(join(tmpdir(), "livekit-chart-"));
  try {
    const metadata = read(chart + "/Chart.yaml");
    const original = yaml(metadata);
    for (const file of [chart + "/values.yaml", release]) {
      expect(manager.managerFilePatterns.some((glob: string) => new Bun.Glob(glob).match(file))).toBe(true);
      const regex = new RegExp(manager.matchStrings[0], "g");
      const matches = [...read(file).matchAll(regex)];
      const sfu = matches.find(match => match.groups?.depName === "livekit/livekit-server");
      expect(sfu?.groups?.currentValue).toBe(original.appVersion);
      mkdirSync(join(dir, dirname(file)), { recursive: true });
      const updatedPin = sfu![0].replace(/v?\d+\.\d+\.\d+(?:@sha256:[a-f0-9]{64})?$/, next + digest);
      if (next !== "latest") {
        expect(new RegExp(manager.matchStrings[0]).exec(updatedPin)?.groups?.currentDigest)
          .toBe(digest.slice(1) || undefined);
      }
      writeFileSync(join(dir, file), read(file).replace(sfu![0], updatedPin));
    }
    const path = join(dir, chart, "Chart.yaml");
    writeFileSync(path, metadata);
    const command = [process.execPath, resolve("scripts/sync-livekit-chart.ts")];
    const run = () => Bun.spawnSync(command, { cwd: dir, stderr: "inherit" }).exitCode;
    if (digest === "" || next === "latest") {
      expect(Bun.spawnSync(command, { cwd: dir, stderr: "ignore" }).exitCode).not.toBe(0);
      expect(read(path)).toBe(metadata);
      return;
    }
    expect(run()).toBe(0);
    const updated = yaml(read(path));
    const [major, minor, patch] = original.version.split(".");
    expect(updated.version).toBe([major, minor, Number(patch) + 1].join("."));
    expect(updated.appVersion).toBe(next);
    expect(yaml(updated.annotations["waddle.social/component-versions"]).sfu).toBe(next);
    expect(yaml(read(join(dir, release))).spec.chart.spec.version)
      .toBe(yaml(read(release)).spec.chart.spec.version);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a companion update refreshes the release inventory and rejects divergent SFU tags", () => {
  const dir = mkdtempSync(join(tmpdir(), "livekit-chart-"));
  try {
    for (const file of [chart + "/values.yaml", chart + "/Chart.yaml", release]) {
      mkdirSync(join(dir, dirname(file)), { recursive: true });
      writeFileSync(join(dir, file), read(file));
    }
    const images = { recorder: "livekit/egress", "captioning-worker": "ghcr.io/waddle-social/worker" };
    const values = chart + "/values.yaml";
    const added = Object.entries(images).map(([name, image]) =>
      `\n${name}:\n  image:\n    repository: ${image}\n    tag: "1.2.3"\n`).join("");
    const pattern = manager.matchStrings[0];
    expect([...added.matchAll(new RegExp(pattern, "g"))].map(m => m.groups?.depName)).toEqual(Object.values(images));
    const pinned = { store: "valkey/valkey", coturn: "coturn/coturn" };
    const bumped = (tags: Record<keyof typeof pinned, string>) => {
      let updated = read(values);
      for (const [name, image] of Object.entries(pinned) as [keyof typeof pinned, string][]) {
        const current = [...updated.matchAll(new RegExp(pattern, "g"))].find(match => match.groups?.depName === image)!;
        updated = updated.replace(current[0], `repository: ${image}\n    tag: ${tags[name]}`);
      }
      return updated + added;
    };
    const valid = { store: "99.0.1" + digest, coturn: "99.0.2" + digest };
    writeFileSync(join(dir, values), bumped(valid));
    const run = () => Bun.spawnSync([process.execPath, resolve("scripts/sync-livekit-chart.ts")], { cwd: dir });
    expect(run().exitCode).toBe(0);
    const metadata = yaml(read(join(dir, chart, "Chart.yaml")));
    const inventory = yaml(metadata.annotations["waddle.social/component-versions"]);
    for (const name of Object.keys(images)) expect(inventory[name]).toBe("1.2.3");
    expect(inventory.store).toBe("99.0.1");
    expect(inventory.coturn).toBe("99.0.2");
    // The chart refuses a store or coturn image that is identified only by its tag.
    for (const name of Object.keys(pinned)) {
      writeFileSync(join(dir, values), bumped({ ...valid, [name]: "99.0.3" }));
      expect(run().exitCode).not.toBe(0);
    }
    writeFileSync(join(dir, values), bumped(valid));
    writeFileSync(join(dir, release), read(release).replace(metadata.appVersion, "v98.1.0"));
    expect(run().exitCode).not.toBe(0);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the Apple update fails if Xcode leaves the old LiveKit resolution in place", () => {
  const dir = mkdtempSync(join(tmpdir(), "livekit-swift-"));
  try {
    const project = "apps/apple/project.yml";
    const lock = "apps/apple/Waddle.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved";
    mkdirSync(join(dir, dirname(lock)), { recursive: true });
    writeFileSync(join(dir, project), read(project));
    writeFileSync(join(dir, lock), read(lock));
    // Exercise the post-upgrade command on Linux too. The external tools stand in
    // for an Xcode resolution that exited successfully without refreshing the pin.
    for (const tool of ["xcodegen", "xcodebuild"]) writeFileSync(join(dir, tool), "#!/bin/sh\nexit 0\n", { mode: 0o755 });
    const run = () => Bun.spawnSync([process.execPath, resolve("scripts/sync-livekit-swift.ts")], {
      cwd: dir, env: { ...process.env, PATH: dir + ":" + process.env.PATH },
    });
    expect(run().exitCode).toBe(0);
    const current = yaml(read(project)).packages.LiveKit.exactVersion;
    writeFileSync(join(dir, project), read(project).replace("exactVersion: " + current, "exactVersion: 99.0.0"));
    expect(run().exitCode).not.toBe(0);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
