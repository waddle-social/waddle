import type {
  ActivityPublication,
  GeneralActivity,
  MoodKind,
  MoodPublication,
} from "@/lib/xmpp/pep-types";
import {
  GENERAL_ACTIVITIES,
  MOOD_KINDS,
} from "@/lib/xmpp/pep-types";

export { GENERAL_ACTIVITIES, MOOD_KINDS };

export interface MoodStatusDraft {
  kind: MoodKind | "";
  text: string;
}

export interface ActivityStatusDraft {
  general: GeneralActivity | "";
  specific: string;
  text: string;
}

export interface ActivityValidationErrors {
  general?: string;
  specific?: string;
}

const SNAKE_CASE_PATTERN = /^[a-z0-9]+(?:_[a-z0-9]+)*$/;

function trimOptional(value: string): string | undefined {
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

export function formatPepKeyword(value: string): string {
  return value
    .split("_")
    .map((segment) => segment.charAt(0).toUpperCase() + segment.slice(1))
    .join(" ");
}

export function normalizeActivitySpecific(value: string): string {
  return value
    .trim()
    .toLowerCase()
    .replace(/['’]/g, "")
    .replace(/[^a-z0-9]+/g, "_")
    .replace(/^_+|_+$/g, "");
}

export function buildMoodPublication(draft: MoodStatusDraft): {
  publication: MoodPublication | null;
  error?: string;
} {
  if (!draft.kind) {
    return {
      publication: null,
      error: "Choose a mood to share.",
    };
  }

  return {
    publication: {
      kind: draft.kind,
      text: trimOptional(draft.text),
    },
  };
}

export function buildActivityPublication(draft: ActivityStatusDraft): {
  publication: ActivityPublication | null;
  errors: ActivityValidationErrors;
} {
  const errors: ActivityValidationErrors = {};

  if (!draft.general) {
    errors.general = "Pick a broad activity first.";
  }

  const specific = normalizeActivitySpecific(draft.specific);
  if (draft.specific.trim().length > 0 && specific.length === 0) {
    errors.specific = "Use letters or numbers for the specific activity.";
  } else if (specific.length > 0 && !SNAKE_CASE_PATTERN.test(specific)) {
    errors.specific = "Specific activity must stay in snake_case.";
  }

  if (errors.general || errors.specific) {
    return { publication: null, errors };
  }

  return {
    publication: {
      general: draft.general as GeneralActivity,
      specific: specific || undefined,
      text: trimOptional(draft.text),
    },
    errors,
  };
}

export function describeMoodPublication(publication: MoodPublication): string {
  const label = formatPepKeyword(publication.kind);
  return publication.text ? `Shared as ${label}: “${publication.text}”` : `Shared as ${label}.`;
}

export function describeActivityPublication(publication: ActivityPublication): string {
  const base = formatPepKeyword(publication.general);
  const specific = publication.specific ? ` · ${formatPepKeyword(publication.specific)}` : "";
  const text = publication.text ? ` — ${publication.text}` : "";
  return `Shared as ${base}${specific}${text}`;
}
