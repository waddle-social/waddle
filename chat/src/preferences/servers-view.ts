import { ref } from "vue";
import {
  readStoredActiveServer,
  readStoredServersView,
  type ServersView,
  writeStoredActiveServer,
  writeStoredServersView,
} from "@/lib/servers-view-preference";

const view = ref<ServersView>(readStoredServersView());
const activeServer = ref<string | null>(readStoredActiveServer());

function setServersView(value: ServersView) {
  view.value = value;
  writeStoredServersView(value);
}

function setActiveServer(domain: string) {
  activeServer.value = domain;
  writeStoredActiveServer(domain);
}

export function useServersView() {
  return { view, activeServer, setServersView, setActiveServer };
}
