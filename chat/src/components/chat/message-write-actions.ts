/** What can be done to one message, beyond reading and copying it. */
interface MessageWriteActions {
  canReact: boolean;
  canEdit: boolean;
  canPin: boolean;
  canDelete: boolean;
}

interface MessageWriteInput {
  /** The message is the user's own. */
  isSelf: boolean;
  /** The user may delete other people's messages here, and this one can be named to the room. */
  canModerate: boolean;
  /** The user may pin here, and the message has an id to pin by. */
  canPin: boolean;
  /**
   * The room is archived: read, and nothing in it changed. The server
   * refuses every message to an archived room, which a reaction, an edit,
   * a pin and a deletion all are.
   */
  readOnly: boolean;
}

/** The changes a message offers. An archived room's messages offer none. */
export function messageWriteActions(input: MessageWriteInput): MessageWriteActions {
  if (input.readOnly) return { canReact: false, canEdit: false, canPin: false, canDelete: false };
  return {
    canReact: true,
    canEdit: input.isSelf,
    canPin: input.canPin,
    canDelete: input.isSelf || input.canModerate,
  };
}
