<script setup lang="ts">
// Settings (shell), opened with Cmd+, or from the palette. Changes apply immediately and
// are persisted with the other ui prefs (stores/ui.ts).
import { computed, onMounted, ref, watch } from "vue";
import { useUiStore } from "@/stores/ui";
import {
  AI_PROVIDERS, DEFAULT_AI_MODELS, DEFAULT_NAME_MODELS, DEFAULT_OLLAMA_URL, PAGE_SIZES, defaultSettings, settings,
  type AIKeepAlive, type AIProvider, type DateStyle, type Density, type NullStyle,
} from "@/lib/settings";
import { aiError, listCliModels, listOllamaModels, pickDefaultOllamaModel, providerLabel } from "@/lib/ai";
import type { AIModel } from "@/api";
import type { Theme } from "@/types";
import { kbd } from "@/lib/kbd";
import Modal from "./Modal.vue";
import Icon from "./Icon.vue";
import TextInput from "./TextInput.vue";

const ui = useUiStore();

const THEMES: { v: Theme; l: string }[] = [
  { v: "system", l: "System" },
  { v: "light", l: "Light" },
  { v: "dark", l: "Dark" },
];
const DENSITIES: { v: Density; l: string }[] = [
  { v: "compact", l: "Compact" },
  { v: "comfortable", l: "Comfortable" },
];
const NULLS: { v: NullStyle; l: string }[] = [
  { v: "NULL", l: "NULL" },
  { v: "null", l: "null" },
  { v: "∅", l: "∅" },
  { v: "empty", l: "Empty" },
];
const sampleDate = new Date(2026, 2, 14, 9, 30, 0);
const DATES = computed<{ v: DateStyle; l: string }[]>(() => [
  { v: "iso", l: "2026-03-14 09:30:00" },
  { v: "local", l: sampleDate.toLocaleString() },
]);
const zoomPct = computed(() => Math.round(settings.zoom * 100) + "%");

// ---- AI (agent CLIs) -----------------------------------------------------------------
type LoadState = "idle" | "loading" | "ok" | "error";
interface CliModels { state: LoadState; list: AIModel[]; error: string; seq: number }
const cli = ref<Record<AIProvider, CliModels>>({
  claude: { state: "idle", list: [], error: "", seq: 0 },
  codex: { state: "idle", list: [], error: "", seq: 0 },
  agy: { state: "idle", list: [], error: "", seq: 0 },
});
const cur = computed(() => cli.value[settings.aiProvider]);
const cliName = computed(() => AI_PROVIDERS.find((p) => p.v === settings.aiProvider)?.cli ?? settings.aiProvider);

async function loadModels(p: AIProvider, force = false) {
  const st = cli.value[p];
  if (!force && (st.state === "ok" || st.state === "loading")) return;
  const seq = ++st.seq;
  st.state = "loading";
  st.error = "";
  try {
    const list = await listCliModels(p);
    if (seq !== st.seq) return;
    st.list = list;
    st.state = "ok";
  } catch (e) {
    if (seq !== st.seq) return;
    st.list = [];
    st.state = "error";
    st.error = aiError(e)?.message ?? `Could not run ${providerLabel(p)}`;
  }
}
const nameProv = computed<AIProvider | null>(() => (settings.nameProvider === "off" ? null : settings.nameProvider || settings.aiProvider));
function loadVisible() {
  if (!settings.aiEnabled) return;
  void loadModels(settings.aiProvider);
  if (nameProv.value) void loadModels(nameProv.value);
}
function setAiEnabled(on: boolean) {
  settings.aiEnabled = on;
  loadVisible();
}
function setProvider(p: AIProvider) {
  settings.aiProvider = p;
  loadVisible();
}

/** Model options of a provider, with the current value first when the CLI did not list it. */
function modelOptions(p: AIProvider, current: string): { name: string; label: string }[] {
  const list = cli.value[p].list.map((m) => ({ name: m.name, label: m.label && m.label !== m.name ? `${m.label} (${m.name})` : m.name }));
  if (current && !list.some((m) => m.name === current)) list.unshift({ name: current, label: current });
  return list;
}
const mainModel = computed({
  get: () => settings.aiModels[settings.aiProvider] ?? "",
  set: (v: string) => (settings.aiModels[settings.aiProvider] = v),
});
const mainModelMissing = computed(() => cur.value.state === "ok" && !!mainModel.value && !cur.value.list.some((m) => m.name === mainModel.value));
function defaultLabel(model: string) {
  return model ? `Default (${model})` : `Default (the CLI's own default)`;
}

// Tab naming: "off", "same" (the provider and model above) or "provider|model" ("" model = that provider's default).
const nameChoice = computed({
  get: () => (settings.nameProvider === "off" ? "off" : settings.nameProvider ? `${settings.nameProvider}|${settings.nameModel}` : "same"),
  set: (v: string) => {
    if (v === "off" || v === "same") {
      settings.nameProvider = v === "off" ? "off" : "";
      settings.nameModel = "";
    } else {
      const [p, m] = v.split("|");
      settings.nameProvider = p as AIProvider;
      settings.nameModel = m ?? "";
    }
    loadVisible();
  },
});
const nameGroups = computed(() =>
  AI_PROVIDERS.map((p) => ({
    provider: p.v,
    label: p.l,
    options: [
      { value: `${p.v}|`, label: defaultLabel(DEFAULT_NAME_MODELS[p.v]) },
      ...modelOptions(p.v, settings.nameProvider === p.v ? settings.nameModel : "").map((m) => ({ value: `${p.v}|${m.name}`, label: m.label })),
    ],
  })),
);
const sameLabel = computed(() => {
  const m = mainModel.value || DEFAULT_AI_MODELS[settings.aiProvider];
  return `Same as above (${providerLabel(settings.aiProvider)}${m ? ` · ${m}` : ""})`;
});

// ---- Local AI (Ollama: inline suggestions only) ---------------------------------------
const KEEP: { v: AIKeepAlive; l: string }[] = [
  { v: "0", l: "Unload right away" },
  { v: "1m", l: "1 min" },
  { v: "5m", l: "5 min" },
  { v: "30m", l: "30 min" },
];
const ollamaModels = ref<AIModel[]>([]);
const ollamaState = ref<LoadState>("idle");
const ollamaError = ref("");
const ollamaUrlDraft = ref(settings.ollamaUrl);
let ollamaSeq = 0;

async function loadOllamaModels() {
  const seq = ++ollamaSeq;
  ollamaState.value = "loading";
  ollamaError.value = "";
  try {
    const list = await listOllamaModels(settings.ollamaUrl);
    if (seq !== ollamaSeq) return;
    ollamaModels.value = list;
    ollamaState.value = "ok";
    if (settings.aiInline && !settings.ollamaModel) settings.ollamaModel = pickDefaultOllamaModel(list);
  } catch (e) {
    if (seq !== ollamaSeq) return;
    ollamaModels.value = [];
    ollamaState.value = "error";
    ollamaError.value = aiError(e)?.message ?? "Could not reach Ollama";
  }
}
function setInline(on: boolean) {
  settings.aiInline = on;
  if (on) void loadOllamaModels();
}
function commitOllamaUrl() {
  const v = ollamaUrlDraft.value.trim() || DEFAULT_OLLAMA_URL;
  ollamaUrlDraft.value = v;
  if (v === settings.ollamaUrl && ollamaState.value !== "idle") return;
  settings.ollamaUrl = v;
  void loadOllamaModels();
}
watch(() => settings.ollamaUrl, (v) => (ollamaUrlDraft.value = v));
const ollamaModelMissing = computed(() => ollamaState.value === "ok" && !!settings.ollamaModel && !ollamaModels.value.some((m) => m.name === settings.ollamaModel));
const fmtSize = (b: number) => (b >= 1e9 ? `${(b / 1e9).toFixed(1)} GB` : `${Math.round(b / 1e6)} MB`);

onMounted(() => {
  loadVisible();
  if (settings.aiInline) void loadOllamaModels();
});

function reset() {
  Object.assign(settings, defaultSettings());
  ollamaModels.value = [];
  ollamaState.value = "idle";
  ui.setTheme("system");
}
</script>

<template>
  <Modal title="Settings" :width="600" @close="ui.closeModal()">
    <div class="grid">
      <label>Theme</label>
      <div class="seg" role="radiogroup" aria-label="Theme">
        <button v-for="t in THEMES" :key="t.v" :class="{ on: ui.theme === t.v }" role="radio" :aria-checked="ui.theme === t.v" @click="ui.setTheme(t.v)">{{ t.l }}</button>
      </div>

      <label>Zoom</label>
      <div class="flex items-center gap-1.5">
        <button class="btn" :title="kbd('Zoom out (⌘-)')" aria-label="Zoom out" @click="ui.zoomOut()">−</button>
        <span class="mono w-12 text-center">{{ zoomPct }}</span>
        <button class="btn" :title="kbd('Zoom in (⌘=)')" aria-label="Zoom in" @click="ui.zoomIn()">+</button>
        <button class="btn ghost" :disabled="settings.zoom === 1" :title="kbd('Reset (⌘0)')" @click="ui.zoomReset()">Reset</button>
      </div>

      <label>Row height</label>
      <div class="seg" role="radiogroup" aria-label="Row height">
        <button v-for="d in DENSITIES" :key="d.v" :class="{ on: settings.density === d.v }" role="radio" :aria-checked="settings.density === d.v" @click="settings.density = d.v">{{ d.l }}</button>
      </div>

      <label for="set-page">Rows per page</label>
      <div>
        <select id="set-page" v-model.number="settings.pageSize" class="input sel">
          <option v-for="n in PAGE_SIZES" :key="n" :value="n">{{ n.toLocaleString() }} rows</option>
        </select>
        <div class="help">For tables you open from now on.</div>
      </div>

      <label>Show NULL as</label>
      <div class="seg mono" role="radiogroup" aria-label="Show NULL as">
        <button v-for="n in NULLS" :key="n.v" :class="{ on: settings.nullStyle === n.v }" role="radio" :aria-checked="settings.nullStyle === n.v" @click="settings.nullStyle = n.v">{{ n.l }}</button>
      </div>

      <label>Dates</label>
      <div>
        <div class="seg mono" role="radiogroup" aria-label="Dates">
          <button v-for="d in DATES" :key="d.v" :class="{ on: settings.dateStyle === d.v }" role="radio" :aria-checked="settings.dateStyle === d.v" @click="settings.dateStyle = d.v">{{ d.l }}</button>
        </div>
        <div class="help">Display only. Editing, copying and filters always use the stored value.</div>
      </div>

      <div class="sect">AI <span class="dim">· agent CLI</span></div>

      <label>AI</label>
      <div>
        <div class="seg" role="radiogroup" aria-label="AI">
          <button :class="{ on: !settings.aiEnabled }" role="radio" :aria-checked="!settings.aiEnabled" @click="setAiEnabled(false)">Off</button>
          <button :class="{ on: settings.aiEnabled }" role="radio" :aria-checked="settings.aiEnabled" @click="setAiEnabled(true)">On</button>
        </div>
        <div class="help">{{ kbd("⌘\\ writes or changes SQL, fixes failed queries, explains queries & plans, converts dialects, filters tables, and names console tabs.") }}</div>
      </div>

      <template v-if="settings.aiEnabled">
        <label>Provider</label>
        <div class="seg" role="radiogroup" aria-label="AI provider">
          <button v-for="p in AI_PROVIDERS" :key="p.v" :class="{ on: settings.aiProvider === p.v }" role="radio" :aria-checked="settings.aiProvider === p.v" @click="setProvider(p.v)">{{ p.l }}</button>
        </div>

        <label for="set-ai-model">Model</label>
        <div>
          <div class="flex items-center gap-1.5">
            <select id="set-ai-model" v-model="mainModel" class="input sel flex-1">
              <option value="">{{ defaultLabel(DEFAULT_AI_MODELS[settings.aiProvider]) }}</option>
              <option v-for="m in modelOptions(settings.aiProvider, mainModel)" :key="m.name" :value="m.name">{{ m.label }}</option>
            </select>
            <button class="btn icon" :title="`Reload available models from ${cliName}`" aria-label="Reload models" :disabled="cur.state === 'loading'" @click="loadModels(settings.aiProvider, true)"><Icon name="refresh" /></button>
          </div>
          <div v-if="cur.state === 'loading'" class="help">Loading models from <span class="mono">{{ cliName }}</span>…</div>
          <div v-else-if="cur.state === 'error'" class="help bad">{{ cur.error }}</div>
          <div v-else-if="mainModelMissing" class="help bad">{{ mainModel }} was not listed by <span class="mono">{{ cliName }}</span>. Pick an available model above.</div>
          <div v-else class="help">Runs through <span class="mono">{{ cliName }}</span> with your own login. Prompts and relevant table/column names are sent; no data rows.</div>
        </div>

        <label for="set-name-model">Tab naming</label>
        <div>
          <select id="set-name-model" v-model="nameChoice" class="input sel w-full">
            <option value="off">Off (use the table name)</option>
            <option value="same">{{ sameLabel }}</option>
            <optgroup v-for="g in nameGroups" :key="g.provider" :label="g.label">
              <option v-for="o in g.options" :key="o.value" :value="o.value">{{ o.label }}</option>
            </optgroup>
          </select>
          <div v-if="nameProv && cli[nameProv].state === 'error'" class="help bad">{{ cli[nameProv].error }}</div>
          <div v-else class="help">Names console tabs and saved queries. A small, fast model like <span class="mono">haiku</span> is plenty.</div>
        </div>
      </template>

      <div class="sect">Local AI <span class="dim">· Ollama (inline suggestions)</span></div>

      <label>Inline suggestions</label>
      <div>
        <div class="seg" role="radiogroup" aria-label="Inline suggestions">
          <button :class="{ on: !settings.aiInline }" role="radio" :aria-checked="!settings.aiInline" @click="setInline(false)">Off</button>
          <button :class="{ on: settings.aiInline }" role="radio" :aria-checked="settings.aiInline" @click="setInline(true)">On</button>
        </div>
        <div class="help">Suggests the rest of the line as gray text while you type in the SQL console; Tab accepts it. Runs on a local Ollama model.</div>
      </div>

      <template v-if="settings.aiInline">
        <label for="set-ollama-url">Ollama URL</label>
        <div>
          <TextInput id="set-ollama-url" v-model="ollamaUrlDraft" class="input w-full mono" :placeholder="DEFAULT_OLLAMA_URL" @change="commitOllamaUrl" @keydown.enter="commitOllamaUrl" />
          <div class="help">Your queries and relevant table/column names stay local at this URL.</div>
        </div>

        <label for="set-ollama-model">Model</label>
        <div>
          <div class="flex items-center gap-1.5">
            <TextInput id="set-ollama-model" v-model.trim="settings.ollamaModel" class="input mono flex-1" list="set-ollama-models" placeholder="e.g. qwen2.5-coder:1.5b" />
            <datalist id="set-ollama-models">
              <option v-for="m in ollamaModels" :key="m.name" :value="m.name">{{ [m.parameterSize, fmtSize(m.sizeBytes)].filter(Boolean).join(" · ") }}</option>
            </datalist>
            <button class="btn icon" title="Reload installed Ollama models" aria-label="Reload Ollama models" :disabled="ollamaState === 'loading'" @click="loadOllamaModels"><Icon name="refresh" /></button>
          </div>
          <div v-if="ollamaState === 'loading'" class="help">Checking Ollama…</div>
          <div v-else-if="ollamaState === 'error'" class="help bad">{{ ollamaError }}</div>
          <div v-else-if="ollamaState === 'ok' && !ollamaModels.length" class="help bad">Ollama is running but has no models. Install one, e.g. <span class="mono">ollama pull qwen2.5-coder:1.5b</span></div>
          <div v-else-if="ollamaModelMissing" class="help bad">{{ settings.ollamaModel }} is not installed. Pick one of the {{ ollamaModels.length }} installed models, or run <span class="mono">ollama pull {{ settings.ollamaModel }}</span></div>
          <div v-else class="help">A small coder model (e.g. <span class="mono">qwen2.5-coder:1.5b</span>) is fast and fills in the middle of a query.</div>
        </div>

        <label>Keep loaded</label>
        <div>
          <div class="seg" role="radiogroup" aria-label="Keep the Ollama model loaded">
            <button v-for="k in KEEP" :key="k.v" :class="{ on: settings.ollamaKeepAlive === k.v }" role="radio" :aria-checked="settings.ollamaKeepAlive === k.v" @click="settings.ollamaKeepAlive = k.v">{{ k.l }}</button>
          </div>
          <div class="help">How long Ollama keeps the model in memory after a request.</div>
        </div>
      </template>
    </div>
    <template #footer>
      <button class="btn ghost mr-auto" @click="reset">Reset to defaults</button>
      <button class="btn primary" @click="ui.closeModal()">Done</button>
    </template>
  </Modal>
</template>

<style scoped>
.grid { display: grid; grid-template-columns: 130px 1fr; gap: 14px 12px; align-items: center; }
label { color: var(--dim); }
.help { margin-top: 3px; font-size: 11px; color: var(--dim); }
.help.bad { color: var(--danger); }
.sect { grid-column: 1 / -1; margin-top: 4px; padding-top: 12px; border-top: 1px solid var(--bd); font-weight: 600; }
.seg { display: inline-flex; padding: 2px; gap: 2px; border: 1px solid var(--bd); border-radius: var(--r); background: var(--bg2); flex-wrap: wrap; }
.seg button { border: 0; background: none; padding: 3px 10px; border-radius: calc(var(--r) - 2px); color: var(--dim); }
.seg button:hover { color: var(--tx); }
.seg button.on { background: var(--bg); color: var(--tx); box-shadow: 0 1px 2px var(--shadow); }
</style>
