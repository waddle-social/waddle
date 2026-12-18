export interface MeetMatch {
  readonly id: "meet";
  /** The pubsub item id of the event the meeting link names. */
  readonly params: { eventId: string };
}

interface MeetMatchInput {
  params: { eventId: string };
}

/** A meeting link: `/meet/<event id>` opens the event's room and call. */
export const meetRoute = {
  id: "meet" as const,
  match(input: MeetMatchInput): MeetMatch {
    return { id: "meet", params: { eventId: input.params.eventId } };
  },
  href(input: MeetMatchInput): string {
    return `/meet/${encodeURIComponent(input.params.eventId)}`;
  },
  tryParse(pathname: string, _searchString: string): MeetMatch | null {
    const segments = pathname.split("/").filter(Boolean);
    if (segments.length !== 2 || segments[0] !== "meet" || !segments[1]) return null;
    let eventId: string;
    try {
      eventId = decodeURIComponent(segments[1]);
    } catch {
      return null;
    }
    return eventId ? { id: "meet", params: { eventId } } : null;
  },
};
