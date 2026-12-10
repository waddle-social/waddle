import { describe, expect, test } from "bun:test";
import { ref } from "vue";
import type { ChannelSummary, MemberSummary } from "@/lib/chat-types";
import { useMemberDirectory } from "@/shell/controllers/use-member-directory";

function directoryFor(channel: ChannelSummary) {
  const members: MemberSummary[] = [
    { jid: "absent@remote.example", username: "absent", affiliation: "member", joined_at: "" },
    { jid: "here@remote.example", username: "here-person", affiliation: "member", joined_at: "" },
  ];
  const waddles = {
    members: ref(members),
    currentChannel: ref(channel),
    memberLoadState: ref("ready"),
  };
  const messaging = {
    roomHats: ref({}),
    roomPresence: ref({ "here-person": "online", anon: "online" }),
    roomAuthority: ref({}),
  };
  return useMemberDirectory({
    waddles: waddles as never,
    messaging: messaging as never,
    memberJidByNick: ref({ "here-person": "here@remote.example" }),
    mentionJidsByNickForSend: ref({}),
    searchUsers: async () => [],
    activeRoomId: ref(null),
    selfJid: ref("me@home.example"),
  });
}

describe("member directory mention picker", () => {
  test("a remote room offers only present occupants with a known real JID", () => {
    const { mentionCandidates } = directoryFor({ id: "r", name: "R", jid: "r@muc.remote.example", remoteHost: "remote.example" });
    expect(mentionCandidates.value.filter((c) => c.kind !== "broadcast").map((c) => c.jid)).toEqual(["here@remote.example"]);
  });

  test("a home room offers its affiliated members too", () => {
    const { mentionCandidates } = directoryFor({ id: "h", name: "H", jid: "h@muc.home.example" });
    expect(mentionCandidates.value.filter((c) => c.kind !== "broadcast").map((c) => c.jid))
      .toEqual(["absent@remote.example", "here@remote.example"]);
  });
});
