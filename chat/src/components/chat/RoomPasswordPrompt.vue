<script setup lang="ts">
import { ref } from "vue";
import { css } from "styled-system/css";
import { btn } from "styled-system/recipes";
import { formClasses as f } from "@/components/modals/form-classes";

const props = defineProps<{
  /** Joins the room with the password; rejects when the room refuses it. */
  join: (password: string) => Promise<void>;
}>();

const password = ref("");
const submitting = ref(false);
const error = ref("");

async function onSubmit() {
  if (!password.value || submitting.value) return;
  submitting.value = true;
  error.value = "";
  try {
    await props.join(password.value);
    password.value = "";
  } catch {
    password.value = "";
    error.value = "That password was not accepted. Check it and try again.";
  } finally {
    submitting.value = false;
  }
}

const formClass = css({ display: "flex", flexDirection: "column", gap: "3", width: "100%", maxWidth: "320px", mx: "auto", mt: "4" });
const alertClass = css({ margin: 0, font: "400 13px/1.4 {fonts.body}", color: "danger.text" });
</script>

<template>
  <form :class="formClass" @submit.prevent="onSubmit">
    <div :class="f.field">
      <label for="room-password" :class="f.label">Room password</label>
      <input
        id="room-password"
        v-model="password"
        :class="f.input"
        type="password"
        autocomplete="off"
        :disabled="submitting"
      />
    </div>
    <p v-if="error" :class="alertClass" role="alert">{{ error }}</p>
    <button type="submit" :class="btn({ variant: 'primary' })" :disabled="!password || submitting">
      {{ submitting ? "Joining…" : "Join room" }}
    </button>
  </form>
</template>
