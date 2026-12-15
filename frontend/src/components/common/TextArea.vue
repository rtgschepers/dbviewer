<script setup lang="ts">
// Textarea with macOS autocapitalize, autocorrect and spellcheck off, since fields hold names, SQL and cell values.
import { ref } from "vue";

defineOptions({ inheritAttrs: false });
const model = defineModel<string | null>();
const el = ref<HTMLTextAreaElement | null>(null);
defineExpose({ el, focus: (opts?: FocusOptions) => el.value?.focus(opts), select: () => el.value?.select() });
</script>

<template>
  <!-- A caller binding :value owns the value (e.g. staged edits), so v-model must not overwrite it. -->
  <textarea v-if="'value' in $attrs" ref="el" autocomplete="off" v-bind="$attrs" autocapitalize="off" autocorrect="off" spellcheck="false"></textarea>
  <textarea v-else ref="el" v-model="model" autocomplete="off" v-bind="$attrs" autocapitalize="off" autocorrect="off" spellcheck="false"></textarea>
</template>
