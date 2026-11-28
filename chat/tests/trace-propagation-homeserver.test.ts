import { afterEach, describe, expect, test } from "bun:test";
import type { Faro } from "@grafana/faro-web-sdk";
import {
  __setFaroForTesting,
  __tracePropagationAllowsForTesting,
  allowTraceHeadersTo,
} from "../src/lib/telemetry";

afterEach(() => {
  __setFaroForTesting(null);
});

describe("trace header propagation to the selected homeserver", () => {
  test("the signed-in homeserver's origin receives trace headers, nothing else does", () => {
    __setFaroForTesting({} as Faro);
    expect(__tracePropagationAllowsForTesting("https://chat.example.net/api/auth/session")).toBe(false);
    allowTraceHeadersTo("https://chat.example.net");
    expect(__tracePropagationAllowsForTesting("https://chat.example.net/api/auth/session")).toBe(true);
    expect(__tracePropagationAllowsForTesting("https://chat.example.net.evil/api")).toBe(false);
    expect(__tracePropagationAllowsForTesting("https://other.example/api")).toBe(false);
  });

  test("only an HTTP(S) origin is accepted", () => {
    __setFaroForTesting({} as Faro);
    allowTraceHeadersTo("javascript:alert(1)");
    allowTraceHeadersTo("not a url");
    expect(__tracePropagationAllowsForTesting("javascript:alert(1)")).toBe(false);
  });

  test("without telemetry nothing is propagated", () => {
    allowTraceHeadersTo("https://chat.example.net");
    expect(__tracePropagationAllowsForTesting("https://chat.example.net/api")).toBe(false);
  });
});
