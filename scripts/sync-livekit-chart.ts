// Renovate runs this once per branch, after replacing image pins in both inputs.
// Preserve comments and the deployed chart selector. Only the published chart advances.
import { readFileSync, writeFileSync } from "node:fs";

// The chart refuses these images unless their tag is a version pinned by digest.
const pinnedByDigest: readonly string[] = ["sfu", "coturn", "store"];
const companions = ["coturn", "store", "recorder", "captioning-worker"] as const;
type Component = typeof companions[number];
type Image = { tag: string };
type Values = { image: Image } & Partial<Record<Component, { image: Image }>>;
type Chart = { version: string; appVersion: string; annotations: Record<string, string> };

function inventory(metadata: Chart) {
  return Bun.YAML.parse(metadata.annotations["waddle.social/component-versions"]) as Record<string, string>;
}

const infra = "infrastructure/waddle.cloud";
const chart = infra + "/charts/livekit-sfu";
const chartFile = chart + "/Chart.yaml";
const source = readFileSync(chartFile, "utf8");
const defaults = Bun.YAML.parse(readFileSync(chart + "/values.yaml", "utf8")) as Values;
const production = Bun.YAML.parse(readFileSync(infra + "/gitops/livekit-sfu/helmrelease.yaml", "utf8")) as { spec: { values: Values } };
const metadata = Bun.YAML.parse(source) as Chart;
const components = inventory(metadata);
if (!/^\d+\.\d+\.\d+$/.test(metadata.version)) throw new Error("Expected a stable chart version");
const [major, minor, patch] = metadata.version.split(".");
const version = [major, minor, Number(patch) + 1].join(".");

let updated = source.replace(/^version: .+$/m, "version: " + version);
for (const component of ["sfu", ...companions] as const) {
  const image = (values: Values) => component === "sfu" ? values.image : values[component]?.image;
  const tag = image(defaults)?.tag;
  const override = image(production.spec.values)?.tag;
  if (tag === undefined && override === undefined && components[component] === "not included") continue;
  const pinned = pinnedByDigest.includes(component) ? /^v?\d[\w.-]*@sha256:[a-f0-9]{64}$/ : /^[\w.-]+(@sha256:[a-f0-9]{64})?$/;
  if (typeof tag !== "string" || !pinned.test(tag) ||
      ((component === "sfu" || override !== undefined) && override !== tag)) {
    throw new Error("Missing or inconsistent " + component + " image tag");
  }
  const release = tag.split("@")[0];
  if (component === "sfu") updated = updated.replace(/^appVersion: .+$/m, "appVersion: " + release);
  updated = updated.replace(new RegExp("^    " + component + ": .+$", "m"), "    " + component + ": " + release);
  components[component] = release;
}
const result = Bun.YAML.parse(updated) as Chart;
const published = inventory(result);
if (result.version !== version || result.appVersion !== components.sfu ||
    Object.keys(components).some(key => components[key] !== published[key])) {
  throw new Error("Chart format changed, refusing an incomplete release");
}
writeFileSync(chartFile, updated);
