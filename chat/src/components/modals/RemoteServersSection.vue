<script setup lang="ts">
import { computed, ref } from "vue";
import { Globe, Loader2, RefreshCw, Search } from "lucide-vue-next";
import { spin } from "@/components/chat/composer-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import { remoteCommunityClasses as r } from "@/components/modals/remote-communities-classes";
import { describeRemoteFailure } from "@/lib/xmpp/remote-outcome";
import { joinedSpaceKey } from "@/lib/xmpp/joined-spaces";
import type { RemoteServerRoom } from "@/lib/xmpp/remote-server";
import type { RemoteCommunities } from "@/waddles/remote-communities";
import { addressErrorMessage, placeholderInitial, removeServerMessage } from "@/waddles/remote-community-presentation";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";

const props = defineProps<{ remote: RemoteCommunities }>();

/** The removal waiting for the user's confirmation. */
const pendingRemoval = ref<{ kind: "server"; domain: string } | { kind: "space"; key: string; name: string } | null>(null);

function confirmRemoval() {
  const pending = pendingRemoval.value;
  pendingRemoval.value = null;
  if (pending?.kind === "server") void props.remote.removeServer(pending.domain);
  else if (pending) void props.remote.removeSpace(pending.key);
}

const domain = ref("");

const browse = computed(() => props.remote.browse.value);
const progress = computed(() => props.remote.addProgress.value);
const servers = computed(() => props.remote.servers.value);
const adding = computed(() => progress.value.state === "working");
const listing = computed(() => (browse.value.state === "ready" ? browse.value.listing : null));
const failure = computed(() => {
  const current = browse.value;
  return current.state === "failed" ? describeRemoteFailure(current.failure, "server") : null;
});
const nothingToAdd = computed(() => {
  const current = listing.value;
  return !!current && current.spaces.length === 0 && current.looseRooms.length === 0;
});

function submit() {
  void props.remote.browseRemoteServer(domain.value);
}

function roomAdded(roomJid: string): boolean {
  const known = props.remote.rooms.value.find((room) => room.roomJid === roomJid);
  return !!known && (known.joined || known.bookmarked);
}

function spaceAdded(serviceJid: string, node: string): boolean {
  const key = joinedSpaceKey({ serviceJid, node });
  return props.remote.spaces.value.some((space) => space.key === key && space.following);
}

function roomTitle(room: RemoteServerRoom): string {
  return room.name ?? room.roomJid;
}

function progressText(): string {
  const current = progress.value;
  if (current.state === "working") return `Joining rooms: ${current.done} of ${current.total}…`;
  if (current.state !== "done") return "";
  const failed = current.failed > 0 ? `, ${current.failed} could not be joined` : "";
  return `Added. ${current.joined} room${current.joined === 1 ? "" : "s"} joined${failed}. Each room's own server decides who may join.`;
}
</script>

<template>
  <section :class="r.section" aria-label="Browse a server">
    <h3 :class="r.sectionTitle">Browse a server</h3>
    <form :class="f.field" @submit.prevent="submit">
      <label for="remote-server-domain" :class="f.label">Server</label>
      <div :class="r.lookupRow">
        <input
          id="remote-server-domain"
          v-model="domain"
          :class="r.addressInput"
          placeholder="waddle.social"
          autocomplete="off"
          spellcheck="false"
        />
        <button :class="r.lookupButton" type="submit" :disabled="browse.state === 'working'">
          <Search aria-hidden="true" />
          Browse
        </button>
      </div>
    </form>

    <div aria-live="polite">
      <p v-if="browse.state === 'invalid'" :class="r.error">{{ addressErrorMessage(browse.error) }}</p>
      <p v-else-if="browse.state === 'home'" :class="r.caption">
        That is your own server. You'll find its rooms and Spaces with your own.
      </p>
      <p v-else-if="browse.state === 'working'" :class="r.working">
        <Loader2 :class="spin" aria-hidden="true" />
        Asking {{ browse.domain }}…
      </p>
      <div v-else-if="failure" :class="r.notice" :data-tone="browse.state === 'failed' && browse.failure.kind === 'outage' ? 'warning' : 'danger'">
        <p :class="r.noticeTitle">{{ failure.title }}</p>
        <p>{{ failure.detail }}</p>
        <button :class="r.button" type="button" @click="submit">
          <RefreshCw aria-hidden="true" />
          Try again
        </button>
      </div>
    </div>

    <template v-if="listing">
      <article :class="r.card">
        <div :class="r.head">
          <Globe :class="r.globe" aria-hidden="true" />
          <div :class="r.text">
            <div :class="r.name">{{ listing.domain }}</div>
            <div :class="r.meta">
              {{ listing.spaces.length }} Space{{ listing.spaces.length === 1 ? "" : "s" }} ·
              {{ listing.looseRooms.length }} other room{{ listing.looseRooms.length === 1 ? "" : "s" }}
            </div>
          </div>
          <button
            :class="r.primaryButton"
            type="button"
            :disabled="adding || nothingToAdd"
            title="Follow every public Space and join its rooms, and join the server's other public rooms"
            @click="props.remote.addEverything(listing)"
          >
            Add everything
          </button>
        </div>
        <p v-if="nothingToAdd" :class="r.caption">
          This server lists no Spaces or rooms you can add.
        </p>
        <p v-if="progress.state !== 'idle'" :class="r.note" role="status">{{ progressText() }}</p>
      </article>

      <article v-for="space in listing.spaces" :key="`${space.serviceJid}:${space.node}`" :class="r.card">
        <div :class="r.head">
          <span :class="r.initialSm" aria-hidden="true">{{ placeholderInitial(space.title, space.node) }}</span>
          <div :class="r.text">
            <div :class="r.name">{{ space.title ?? space.node }}</div>
            <div :class="r.meta">Space · {{ space.rooms ? space.rooms.length : "?" }} rooms</div>
          </div>
          <span v-if="spaceAdded(space.serviceJid, space.node)" :class="r.note">Added</span>
          <button
            v-else
            :class="r.button"
            type="button"
            :disabled="adding"
            title="Follow the Space and join its rooms"
            @click="props.remote.addSpace(space)"
          >
            Add space
          </button>
        </div>
        <p v-if="space.description" :class="r.body">{{ space.description }}</p>
        <p v-if="space.rooms === null" :class="r.caption">The Space's rooms could not be read.</p>
        <ul v-else-if="space.rooms.length > 0" :class="r.list">
          <li v-for="room in space.rooms" :key="room.roomJid" :class="r.row">
            <div :class="r.text">
              <div :class="r.name">{{ roomTitle(room) }}</div>
              <div :class="r.meta">{{ room.roomJid }}{{ room.hosted ? "" : " · on another server" }}</div>
            </div>
            <span v-if="roomAdded(room.roomJid)" :class="r.note">Added</span>
            <button v-else :class="r.button" type="button" :disabled="adding" @click="props.remote.addChannel(room)">
              Add room
            </button>
          </li>
        </ul>
      </article>

      <article v-if="listing.looseRooms.length > 0" :class="r.card">
        <div :class="r.name">Rooms in no Space</div>
        <ul :class="r.list">
          <li v-for="room in listing.looseRooms" :key="room.roomJid" :class="r.row">
            <div :class="r.text">
              <div :class="r.name">{{ roomTitle(room) }}</div>
              <div :class="r.meta">{{ room.roomJid }}</div>
            </div>
            <span v-if="roomAdded(room.roomJid)" :class="r.note">Added</span>
            <button v-else :class="r.button" type="button" :disabled="adding" @click="props.remote.addChannel(room)">
              Add room
            </button>
          </li>
        </ul>
      </article>
    </template>
  </section>

  <section v-if="servers.length > 0" :class="r.section" aria-label="Your servers">
    <h3 :class="r.sectionTitle">Your servers</h3>
    <article v-for="server in servers" :key="server.domain" :class="r.card">
      <div :class="r.head">
        <Globe :class="r.globe" aria-hidden="true" />
        <div :class="r.text">
          <div :class="r.name">{{ server.domain }}</div>
          <div :class="r.meta">
            {{ server.spaces.length }} Space{{ server.spaces.length === 1 ? "" : "s" }} ·
            {{ server.spaceRooms.length + server.looseRooms.length }} room{{ server.spaceRooms.length + server.looseRooms.length === 1 ? "" : "s" }}
          </div>
        </div>
        <button
          :class="r.dangerButton"
          type="button"
          title="Unfollow its Spaces, leave its rooms and delete their bookmarks"
          @click="pendingRemoval = { kind: 'server', domain: server.domain }"
        >
          Remove server
        </button>
      </div>
      <ul v-if="server.spaces.length > 0 || server.looseRooms.length > 0" :class="r.list">
        <li v-for="space in server.spaces" :key="space.key" :class="r.row">
          <div :class="r.text">
            <div :class="r.name">{{ space.name ?? space.node }}</div>
            <div :class="r.meta">Space</div>
          </div>
          <button
            :class="r.dangerButton"
            type="button"
            title="Unfollow the Space, leave its rooms and delete their bookmarks"
            @click="pendingRemoval = { kind: 'space', key: space.key, name: space.name ?? space.node }"
          >
            Remove space
          </button>
        </li>
        <li v-for="room in server.looseRooms" :key="room.roomJid" :class="r.row">
          <div :class="r.text">
            <div :class="r.name">{{ room.name ?? room.roomJid }}</div>
            <div :class="r.meta">{{ room.roomJid }}</div>
          </div>
          <button
            :class="r.dangerButton"
            type="button"
            title="Leave the room and delete its bookmark"
            @click="props.remote.removeChannel(room.roomJid)"
          >
            Remove room
          </button>
        </li>
      </ul>
    </article>
  </section>

  <ConfirmDialog
    :open="pendingRemoval !== null"
    :title="pendingRemoval?.kind === 'space' ? 'Remove space?' : 'Remove server?'"
    :message="pendingRemoval?.kind === 'space'
      ? `You will unfollow ${pendingRemoval.name} and leave its rooms, and their bookmarks are deleted on all your devices. The space itself is not changed; you can add it again later.`
      : removeServerMessage(pendingRemoval?.domain ?? 'this server')"
    :confirm-label="pendingRemoval?.kind === 'space' ? 'Remove space' : 'Remove server'"
    destructive
    @update:open="(v: boolean) => { if (!v) pendingRemoval = null }"
    @confirm="confirmRemoval"
  />
</template>
