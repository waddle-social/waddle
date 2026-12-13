import { describe, expect, test } from "bun:test";
import { BackupCodecPolicy } from "./helpers/connected-livekit";
import { videoCodecSupport } from "../src/lib/calls/video-codec/support";
import { videoPublishPlan } from "../src/lib/calls/video-codec/video-publish";

const capable = videoCodecSupport({
  encode: ["video/vp8", "video/vp9"],
  decode: ["video/vp8", "video/vp9"],
});
const incapable = videoCodecSupport({ encode: ["video/vp8"], decode: ["video/vp8"] });
const noCodecs = videoCodecSupport({ encode: [], decode: [] });
const vp9OnlyEncode = videoCodecSupport({ encode: ["video/vp9"], decode: ["video/vp9"] });

describe("videoPublishPlan — screen-share on a VP9-capable device", () => {
  test("publishes VP9", () => {
    const plan = videoPublishPlan({ source: "screen", capability: capable });
    expect(plan.publish.videoCodec).toBe("vp9");
  });

  test("enables SVC and an explicit VP8 backup codec", () => {
    const plan = videoPublishPlan({ source: "screen", capability: capable });
    expect(plan.publish.scalabilityMode).toMatch(/^L\d+T\d+/);
    expect(plan.publish.backupCodec).toEqual({ codec: "vp8" });
  });

  test("keeps capable viewers on VP9 in a mixed room via multi-codec simulcast", () => {
    // 'everybody good, capable devices better': the presenter sends VP9 AND
    // the VP8 backup at once, so a VP8-only (iOS) viewer can't drag capable
    // viewers down to VP8 the way the default regression policy would.
    const plan = videoPublishPlan({ source: "screen", capability: capable });
    expect(plan.publish.backupCodecPolicy).toBe(BackupCodecPolicy.SIMULCAST);
  });

  test("raises the focal-stream bitrate ceiling (~5 Mbps top layer) at a 24-30 fps target", () => {
    const plan = videoPublishPlan({ source: "screen", capability: capable });
    expect(plan.publish.screenShareEncoding?.maxBitrate).toBe(5_000_000);
    const fps = plan.publish.screenShareEncoding?.maxFramerate ?? 0;
    expect(fps).toBeGreaterThanOrEqual(24);
    expect(fps).toBeLessThanOrEqual(30);
  });

  test("sheds frames before resolution under pressure (text stays readable)", () => {
    const plan = videoPublishPlan({ source: "screen", capability: capable });
    expect(plan.publish.degradationPreference).toBe("maintain-resolution");
  });

  test("captures at source resolution capped at ~1440p with contentHint detail", () => {
    const plan = videoPublishPlan({ source: "screen", capability: capable });
    expect(plan.capture?.contentHint).toBe("detail");
    expect(plan.capture?.resolution?.height).toBe(1440);
  });
});

describe("videoPublishPlan — screen-share on a VP9-incapable device (iOS)", () => {
  test("falls back to VP8 with no SVC and no backup codec", () => {
    const plan = videoPublishPlan({ source: "screen", capability: incapable });
    expect(plan.publish.videoCodec).toBe("vp8");
    expect(plan.publish.scalabilityMode).toBeUndefined();
    expect(plan.publish.backupCodec).toBeUndefined();
  });

  test("keeps the fallback first-class: same raised bitrate, framerate and capture cap", () => {
    const fallback = videoPublishPlan({ source: "screen", capability: incapable });
    const best = videoPublishPlan({ source: "screen", capability: capable });
    expect(fallback.publish.screenShareEncoding).toEqual(best.publish.screenShareEncoding);
    expect(fallback.publish.degradationPreference).toBe("maintain-resolution");
    expect(fallback.capture).toEqual(best.capture);
  });
});

describe("videoPublishPlan — codec gating matches the probe (no codec the device can't do)", () => {
  test("when neither VP9 nor VP8 is reported available, leave videoCodec unset for LiveKit to pick", () => {
    // e.g. a platform without getCapabilities: forcing a specific codec could
    // override LiveKit's own (working) default with one the browser can't do.
    const plan = videoPublishPlan({ source: "screen", capability: noCodecs });
    expect(plan.publish.videoCodec).toBeUndefined();
    expect(plan.publish.backupCodec).toBeUndefined();
    expect(plan.publish.backupCodecPolicy).toBeUndefined();
  });

  test("VP9 without an available VP8 baseline explicitly disables the backup (false, not omitted)", () => {
    // `backupCodec` must be `false`, not just omitted: LiveKit merges per-publish
    // options over `publishDefaults`, whose `backupCodec` default is `true`, so
    // an omitted value silently re-enables a VP8 backup — forcing the exact codec
    // the probe reported unavailable. `false` is what actually honors the gating.
    const plan = videoPublishPlan({ source: "screen", capability: vp9OnlyEncode });
    expect(plan.publish.videoCodec).toBe("vp9");
    expect(plan.publish.backupCodec).toBe(false);
    expect(plan.publish.backupCodecPolicy).toBeUndefined();
  });
});

describe("videoPublishPlan — Safari-17 capture-resolution bug", () => {
  test("omits the explicit resolution when the browser can't be constrained, keeping contentHint", () => {
    const plan = videoPublishPlan({
      source: "screen",
      capability: capable,
      screenCapture: { canConstrainResolution: false },
    });
    expect(plan.capture?.resolution).toBeUndefined();
    expect(plan.capture?.contentHint).toBe("detail");
  });

  test("applies the 1440p cap when the browser can be constrained", () => {
    const plan = videoPublishPlan({
      source: "screen",
      capability: capable,
      screenCapture: { canConstrainResolution: true },
    });
    expect(plan.capture?.resolution?.height).toBe(1440);
  });
});

describe("videoPublishPlan — pure: returns fresh objects callers can't alias", () => {
  test("two screen plans don't share mutable option objects", () => {
    const a = videoPublishPlan({ source: "screen", capability: capable });
    const b = videoPublishPlan({ source: "screen", capability: capable });
    expect(a.publish).not.toBe(b.publish);
    expect(a.capture).not.toBe(b.capture);
    expect(a.publish.screenShareEncoding).not.toBe(b.publish.screenShareEncoding);
  });
});

describe("videoPublishPlan — camera on a VP9-capable device", () => {
  test("publishes VP9", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.publish.videoCodec).toBe("vp9");
  });

  test("enables L3T3 spatial+temporal SVC and an explicit VP8 backup codec", () => {
    // Unlike the screen share (forced to temporal-only L1T3), the camera can
    // encode spatial layers, so L3 gives the 720/360/180 ladder subscribers
    // adapt down — small tiles pull the 180p layer, a spotlight the 720p one.
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.publish.scalabilityMode).toBe("L3T3");
    expect(plan.publish.backupCodec).toMatchObject({ codec: "vp8" });
  });

  test("keeps capable viewers on VP9 in a mixed room via multi-codec simulcast", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.publish.backupCodecPolicy).toBe(BackupCodecPolicy.SIMULCAST);
  });

  test("caps the top layer at the 720p band (~1.7 Mbps), below the old 1080p ~3 Mbps", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.publish.videoEncoding?.maxBitrate).toBe(1_700_000);
    const fps = plan.publish.videoEncoding?.maxFramerate ?? 0;
    expect(fps).toBeGreaterThanOrEqual(24);
    expect(fps).toBeLessThanOrEqual(30);
  });

  test("caps the VP8 backup at the same 720p band so the fallback never exceeds it", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    const backup = plan.publish.backupCodec;
    expect(backup).not.toBe(false);
    if (backup && backup !== true) {
      expect(backup.encoding?.maxBitrate).toBe(1_700_000);
    }
  });

  test("caps capture at 720p — no longer the old 1080p ceiling", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.capture?.resolution?.width).toBe(1280);
    expect(plan.capture?.resolution?.height).toBe(720);
  });

  test("a talking head sheds resolution before framerate (maintain-framerate)", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.publish.degradationPreference).toBe("maintain-framerate");
  });

  test("camera capture sets resolution but no deviceId, so the room default survives LiveKit's merge", () => {
    const plan = videoPublishPlan({ source: "camera", capability: capable });
    expect(plan.capture).toEqual({ resolution: { width: 1280, height: 720, frameRate: 30 } });
    // No deviceId: LiveKit's merge-without-overwriting fills the room's chosen
    // camera in; if the builder set one here it would clobber that choice.
    expect("deviceId" in plan.capture).toBe(false);
  });
});

describe("videoPublishPlan — camera on a VP9-incapable device (iOS)", () => {
  test("falls back to VP8 with no SVC and no backup codec", () => {
    const plan = videoPublishPlan({ source: "camera", capability: incapable });
    expect(plan.publish.videoCodec).toBe("vp8");
    expect(plan.publish.scalabilityMode).toBeUndefined();
    expect(plan.publish.backupCodec).toBeUndefined();
  });

  test("keeps the fallback first-class: same 720p capture cap, encoding and degradation", () => {
    const fallback = videoPublishPlan({ source: "camera", capability: incapable });
    const best = videoPublishPlan({ source: "camera", capability: capable });
    expect(fallback.capture).toEqual(best.capture);
    expect(fallback.publish.videoEncoding).toEqual(best.publish.videoEncoding);
    expect(fallback.publish.degradationPreference).toBe("maintain-framerate");
  });
});

describe("videoPublishPlan — camera codec gating matches the probe", () => {
  test("neither codec available → videoCodec unset for LiveKit to pick, still 720p", () => {
    const plan = videoPublishPlan({ source: "camera", capability: noCodecs });
    expect(plan.publish.videoCodec).toBeUndefined();
    expect(plan.publish.backupCodec).toBeUndefined();
    expect(plan.publish.backupCodecPolicy).toBeUndefined();
    expect(plan.capture.resolution?.height).toBe(720);
  });

  test("VP9 without an available VP8 baseline explicitly disables the backup (false, not omitted)", () => {
    // See the screen-share twin: an omitted `backupCodec` inherits LiveKit's
    // `publishDefaults.backupCodec = true` and re-enables a VP8 backup the probe
    // said the device can't do. `false` is the value that honors the gating.
    const plan = videoPublishPlan({ source: "camera", capability: vp9OnlyEncode });
    expect(plan.publish.videoCodec).toBe("vp9");
    expect(plan.publish.scalabilityMode).toBe("L3T3");
    expect(plan.publish.backupCodec).toBe(false);
    expect(plan.publish.backupCodecPolicy).toBeUndefined();
  });
});

describe("videoPublishPlan — camera is pure: callers can't alias shared objects", () => {
  test("two camera plans don't share mutable option objects", () => {
    const a = videoPublishPlan({ source: "camera", capability: capable });
    const b = videoPublishPlan({ source: "camera", capability: capable });
    expect(a.publish).not.toBe(b.publish);
    expect(a.capture).not.toBe(b.capture);
    expect(a.publish.videoEncoding).not.toBe(b.publish.videoEncoding);
  });
});
