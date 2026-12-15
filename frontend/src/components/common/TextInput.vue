<script setup lang="ts">
// Text input with macOS autocapitalize, autocorrect and spellcheck off, since fields hold names, hosts, SQL and cell values.
import { ref } from "vue";

defineOptions({ inheritAttrs: false });
const model = defineModel<string | number | null>();
const el = ref<HTMLInputElement | null>(null);
defineExpose({ el, focus: (opts?: FocusOptions) => el.value?.focus(opts), select: () => el.value?.select() });
</script>

<template>
  <!-- A caller binding :value owns the value (e.g. staged edits), so v-model must not overwrite it. -->
  <input v-if="'value' in $attrs" ref="el" autocomplete="off" v-bind="$attrs" autocapitalize="off" autocorrect="off" spellcheck="false" />
  <input v-else ref="el" v-model="model" autocomplete="off" v-bind="$attrs" autocapitalize="off" autocorrect="off" spellcheck="false" />
</template>
