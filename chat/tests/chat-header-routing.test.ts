import { describe, expect, test } from "bun:test";
import { parse, type AttributeNode, type DirectiveNode, type ElementNode, type RootNode } from "vue/compiler-sfc";

const ELEMENT_NODE = 1;
const ATTRIBUTE_NODE = 6;
const DIRECTIVE_NODE = 7;

describe("ChatHeader notification settings routing", () => {
  test("routes room notification settings by the room's kind before direct chats", async () => {
    const source = await Bun.file(new URL("../src/components/chat/ChatHeader.vue", import.meta.url)).text();
    const { descriptor } = parse(source);
    const buttons = findElements(descriptor.template?.ast, "NotifyModeButton");

    // One pair for the wide toolbar, one pair (`variant="submenu"`) in
    // the compact overflow menu; both must route identically.
    expect(buttons).toHaveLength(4);
    for (const [roomButton, dmButton] of [buttons.slice(0, 2), buttons.slice(2, 4)]) {
      expect(directiveExp(roomButton, "if")).toBe("channel?.jid");
      expect(bindExp(roomButton, "room-jid")).toBe("channel.jid");
      expect(bindExp(roomButton, "conversation-kind")).toBe("roomConversationKind(channel.features)");

      expect(directiveExp(dmButton, "else-if")).toBe("dmPeer?.peerJid");
      expect(bindExp(dmButton, "room-jid")).toBe("dmPeer.peerJid");
      expect(attributeValue(dmButton, "conversation-kind")).toBe("direct-chat");
    }
    expect(attributeValue(buttons[2], "variant")).toBe("submenu");
    expect(attributeValue(buttons[3], "variant")).toBe("submenu");
  });
});

function findElements(root: RootNode | undefined, tag: string): ElementNode[] {
  if (!root) return [];
  const matches: ElementNode[] = [];
  const visit = (node: RootNode["children"][number]) => {
    if (node.type === ELEMENT_NODE) {
      if (node.tag === tag) matches.push(node);
      node.children.forEach(visit);
    }
  };
  root.children.forEach(visit);
  return matches;
}

function directiveExp(element: ElementNode, name: string): string | undefined {
  const directive = element.props.find((prop): prop is DirectiveNode =>
    prop.type === DIRECTIVE_NODE && prop.name === name,
  );
  return directive?.exp?.loc.source;
}

function bindExp(element: ElementNode, arg: string): string | undefined {
  const directive = element.props.find((prop): prop is DirectiveNode =>
    prop.type === DIRECTIVE_NODE && prop.name === "bind" && prop.arg?.loc.source === arg,
  );
  return directive?.exp?.loc.source;
}

function attributeValue(element: ElementNode, name: string): string | undefined {
  const attribute = element.props.find((prop): prop is AttributeNode =>
    prop.type === ATTRIBUTE_NODE && prop.name === name,
  );
  return attribute?.value?.content;
}
