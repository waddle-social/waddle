/** UI noun for a call: a room (MUC) call is a "huddle", a 1:1 is a "call". */
export function callNoun(muc: boolean): "huddle" | "call" {
  return muc ? "huddle" : "call";
}

/** Verb for ending it: you leave a huddle, you hang up a 1:1 call. */
export function callEndVerb(muc: boolean): "Leave" | "Hang up" {
  return muc ? "Leave" : "Hang up";
}
