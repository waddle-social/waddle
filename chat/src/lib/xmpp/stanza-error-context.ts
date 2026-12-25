/**
 * Extraction of RFC 6120 §8.3 stanza-error context from a rejected wasm
 * promise, shared by every flow that reports XMPP failures to telemetry
 * (muc#admin member list, disco, MUC join). The bridge rejects with an
 * `Error` carrying `condition` / `errorType` / `text` properties (or the
 * legacy `{ condition }` / `{ error: { condition } }` shapes); anything
 * else yields an empty context.
 */
import type { XmppStanzaErrorType } from "@/lib/xmpp/types";

export interface StanzaErrorContext {
  condition?: string;
  errorType?: XmppStanzaErrorType;
}

const STANZA_ERROR_TYPES: ReadonlySet<string> = new Set([
  "auth",
  "cancel",
  "continue",
  "modify",
  "wait",
  "unknown",
]);

export function stanzaErrorContext(error: unknown): StanzaErrorContext {
  const source = stanzaErrorSource(error);
  if (!source) return {};
  const { condition, errorType } = source as {
    condition?: unknown;
    errorType?: unknown;
  };
  const normalizedCondition = typeof condition === "string" ? condition.trim().toLowerCase() : "";
  return {
    ...(normalizedCondition ? { condition: normalizedCondition } : {}),
    ...(isStanzaErrorType(errorType) ? { errorType } : {}),
  };
}

/**
 * The human-readable `<text/>` the server sent with its stanza error (RFC 6120
 * §8.3.2), for the user who caused it. It is not part of
 * {@link StanzaErrorContext}: that goes to telemetry, and a text may name
 * people and servers.
 */
export function stanzaErrorText(error: unknown): string | undefined {
  const text = (stanzaErrorSource(error) as { text?: unknown } | undefined)?.text;
  return typeof text === "string" && text.trim() ? text.trim() : undefined;
}

/** An application-specific condition (RFC 6120 §8.3.4), named by its element. */
export interface ApplicationCondition {
  namespace: string;
  name: string;
}

/**
 * The application-specific condition a refusal carries, if any. Reads a
 * rejected IQ promise (`applicationCondition` and its namespace on the
 * `Error`), and the `error` of a rejected message or an error presence
 * (`application_condition`).
 */
export function applicationCondition(error: unknown): ApplicationCondition | undefined {
  if (typeof error !== "object" || error === null) return undefined;
  const source = error as {
    applicationCondition?: unknown;
    applicationConditionNamespace?: unknown;
    application_condition?: { namespace?: unknown; name?: unknown } | null;
  };
  const nested = source.application_condition;
  const [namespace, name] = nested
    ? [nested.namespace, nested.name]
    : [source.applicationConditionNamespace, source.applicationCondition];
  return typeof namespace === "string" && typeof name === "string" ? { namespace, name } : undefined;
}

function isStanzaErrorType(value: unknown): value is XmppStanzaErrorType {
  return typeof value === "string" && STANZA_ERROR_TYPES.has(value);
}

function stanzaErrorSource(error: unknown): object | undefined {
  if (typeof error !== "object" || error === null) return undefined;
  if (typeof (error as { condition?: unknown }).condition === "string") return error;
  const nested = (error as { error?: unknown }).error;
  if (typeof nested !== "object" || nested === null) return undefined;
  return typeof (nested as { condition?: unknown }).condition === "string" ? nested : undefined;
}
