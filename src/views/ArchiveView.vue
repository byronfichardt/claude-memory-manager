<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import { useRoute, useRouter } from "vue-router";
import { useTauri } from "@/composables/useTauri";
import { useAppStore } from "@/stores/app";
import type { Memory } from "@/types";

const PAGE = 50;

const route = useRoute();
const router = useRouter();
const tauri = useTauri();
const app = useAppStore();

const query = ref("");
const memories = ref<Memory[]>([]);
const total = ref(0);
const loading = ref(true);
const loadingMore = ref(false);
const error = ref<string | null>(null);
const expanded = ref<Set<string>>(new Set());
const moveLabel = ref<string | null>(null);

const moveId = computed(() =>
  typeof route.query.move === "string" ? route.query.move : null,
);

let searchTimer: ReturnType<typeof setTimeout> | null = null;
// Guards against a slow earlier search landing after a later one.
let request = 0;

async function load(reset: boolean) {
  const mine = ++request;
  error.value = null;
  if (reset) loading.value = true;
  else loadingMore.value = true;
  try {
    const page = await tauri.listArchivedMemories(
      query.value,
      moveId.value,
      PAGE,
      reset ? 0 : memories.value.length,
    );
    if (mine !== request) return;
    total.value = page.total;
    memories.value = reset ? page.memories : [...memories.value, ...page.memories];
  } catch (e) {
    if (mine === request) error.value = String(e);
  } finally {
    if (mine === request) {
      loading.value = false;
      loadingMore.value = false;
    }
  }
}

async function loadMoveLabel() {
  moveLabel.value = null;
  if (!moveId.value) return;
  const latest = await tauri.workplaceLatest().catch(() => null);
  moveLabel.value = latest?.move.id === moveId.value ? latest.move.label : null;
}

async function restore(m: Memory) {
  error.value = null;
  try {
    await tauri.restoreMemory(m.id);
    memories.value = memories.value.filter((x) => x.id !== m.id);
    total.value = Math.max(total.value - 1, 0);
    app.loadStatus();
    app.loadTopics();
  } catch (e) {
    error.value = String(e);
  }
}

function clearMove() {
  router.replace({ name: "archive" });
}

function toggleExpanded(id: string) {
  const next = new Set(expanded.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  expanded.value = next;
}

function scopeLabel(m: Memory): string {
  return m.project ? (m.project.split(/[\\/]/).filter(Boolean).pop() ?? m.project) : "all projects";
}

function kindLabel(m: Memory): string {
  return m.memory_type === "feedback" ? "standing rule" : (m.memory_type ?? "memory");
}

function summaryOf(m: Memory): string {
  const text = m.description || m.content;
  return text.length > 200 ? `${text.slice(0, 200)}…` : text;
}

const dateFormat = new Intl.DateTimeFormat(undefined, {
  day: "numeric",
  month: "short",
  year: "numeric",
});
function archivedOn(m: Memory): string {
  return m.archived_at ? dateFormat.format(new Date(m.archived_at * 1000)) : "";
}

const numberFormat = new Intl.NumberFormat();

watch(query, () => {
  if (searchTimer) clearTimeout(searchTimer);
  searchTimer = setTimeout(() => load(true), 250);
});

watch(moveId, () => {
  loadMoveLabel();
  load(true);
});

onMounted(() => {
  loadMoveLabel();
  load(true);
});
</script>

<template>
  <div class="page">
    <div class="page-head">
      <button class="back-link" @click="router.back()">
        <span class="back-arrow" aria-hidden="true">←</span>
        Back
      </button>
      <h1 class="page-title">Archived memories</h1>
      <p class="page-lede">
        Kept in the store, never shown to Claude. Restoring one puts it back
        into recall.
      </p>
    </div>

    <div class="toolbar">
      <input
        v-model="query"
        class="text-input"
        type="search"
        placeholder="Search archived memories…"
        aria-label="Search archived memories"
      />
      <span class="total">
        <span class="num">{{ numberFormat.format(total) }}</span>
        {{ query.trim() ? (total === 1 ? "match" : "matches") : "archived" }}
      </span>
    </div>

    <div v-if="moveId" class="filter-chip">
      <span>
        Only what was archived when leaving
        <strong>{{ moveLabel ?? "a workplace" }}</strong>
      </span>
      <button class="chip-clear" aria-label="Show all archived memories" @click="clearMove">×</button>
    </div>

    <div v-if="error" class="error">{{ error }}</div>

    <div v-if="loading" class="quiet">Loading…</div>
    <div v-else-if="memories.length === 0" class="quiet">
      {{ query.trim() ? "Nothing archived matches that." : "Nothing is archived." }}
    </div>

    <template v-else>
      <div v-for="m in memories" :key="m.id" class="card">
        <div class="row">
          <div class="row-main">
            <div class="badges">
              <span class="badge" :class="`type-${m.memory_type ?? 'none'}`">{{ kindLabel(m) }}</span>
              <span class="badge scope">{{ scopeLabel(m) }}</span>
              <span v-if="archivedOn(m)" class="when">archived {{ archivedOn(m) }}</span>
            </div>
            <div class="label">{{ m.title }}</div>
            <p class="text" :class="{ 'is-full': expanded.has(m.id) }">
              {{ expanded.has(m.id) ? m.content : summaryOf(m) }}
            </p>
            <button
              v-if="m.content.length > summaryOf(m).length || m.description"
              class="text-toggle"
              @click="toggleExpanded(m.id)"
            >
              {{ expanded.has(m.id) ? "Show less" : "Show the full memory" }}
            </button>
          </div>
          <button class="ghost-btn sm" @click="restore(m)">Restore</button>
        </div>
      </div>

      <button
        v-if="memories.length < total"
        class="ghost-btn more"
        :disabled="loadingMore"
        @click="load(false)"
      >
        {{ loadingMore ? "Loading…" : `Show more (${numberFormat.format(total - memories.length)} left)` }}
      </button>
    </template>
  </div>
</template>

<style scoped>
.page {
  max-width: 42rem;
  margin: 0 auto;
  padding: 1.5rem 1.5rem 3rem;
}
.page-head { margin-bottom: 1.25rem; }
.back-link {
  display: inline-flex;
  align-items: center;
  gap: 0.3125rem;
  padding: 0.25rem 0.5rem 0.25rem 0.375rem;
  margin-left: -0.5rem;
  background: none;
  border: none;
  color: var(--color-text-muted);
  font-size: 0.75rem;
  cursor: pointer;
  border-radius: 0.25rem;
  font-family: inherit;
}
.back-link:hover {
  color: var(--color-text-primary);
  background: var(--color-surface-hover);
}
.page-title {
  margin: 0.75rem 0 0;
  font-size: 1.5rem;
  font-weight: 600;
  color: var(--color-text-primary);
  letter-spacing: -0.02em;
}
.page-lede {
  margin: 0.5rem 0 0;
  font-size: 0.8125rem;
  line-height: 1.55;
  color: var(--color-text-secondary);
}
.quiet { font-size: 0.8125rem; color: var(--color-text-muted); padding: 1rem 0; }

.toolbar {
  display: flex;
  align-items: center;
  gap: 0.75rem;
  margin-bottom: 0.75rem;
}
.text-input {
  flex: 1;
  min-width: 0;
  padding: 0.4375rem 0.625rem;
  font-size: 0.8125rem;
  font-family: inherit;
  color: var(--color-text-primary);
  background: var(--color-surface);
  border: 1px solid var(--color-border);
  border-radius: 0.3125rem;
}
.text-input::placeholder { color: var(--color-text-muted); }
.text-input:focus { border-color: var(--color-accent-muted); outline: none; }
.total { font-size: 0.75rem; color: var(--color-text-secondary); white-space: nowrap; }
.num {
  color: var(--color-text-primary);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}

.filter-chip {
  display: inline-flex;
  align-items: center;
  gap: 0.5rem;
  margin-bottom: 0.75rem;
  padding: 0.25rem 0.375rem 0.25rem 0.625rem;
  border: 1px solid color-mix(in srgb, var(--color-accent) 30%, transparent);
  background: color-mix(in srgb, var(--color-accent) 8%, transparent);
  border-radius: 999px;
  font-size: 0.6875rem;
  color: var(--color-text-secondary);
}
.filter-chip strong { color: var(--color-text-primary); font-weight: 600; }
.chip-clear {
  width: 1.125rem;
  height: 1.125rem;
  padding: 0;
  border: none;
  border-radius: 50%;
  background: none;
  color: var(--color-text-muted);
  font-size: 0.875rem;
  line-height: 1;
  cursor: pointer;
}
.chip-clear:hover { color: var(--color-text-primary); background: var(--color-surface-hover); }

.card {
  border: 1px solid var(--color-border);
  background: var(--color-surface-alt);
  border-radius: 0.5rem;
  padding: 0.75rem 1rem;
  margin-bottom: 0.375rem;
}
.row {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 1rem;
}
.row-main { min-width: 0; flex: 1; }
.label {
  font-size: 0.8125rem;
  font-weight: 500;
  line-height: 1.4;
  color: var(--color-text-primary);
}
.badges {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.375rem;
  margin-bottom: 0.375rem;
}
.badge {
  font-size: 0.625rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.05em;
  padding: 0.0625rem 0.375rem;
  border-radius: 0.1875rem;
  border: 1px solid var(--color-border);
  color: var(--color-text-secondary);
}
.badge.type-user { color: var(--color-type-user); border-color: color-mix(in srgb, var(--color-type-user) 40%, transparent); }
.badge.type-feedback { color: var(--color-type-feedback); border-color: color-mix(in srgb, var(--color-type-feedback) 40%, transparent); }
.badge.type-project { color: var(--color-type-project); border-color: color-mix(in srgb, var(--color-type-project) 40%, transparent); }
.badge.type-reference { color: var(--color-type-reference); border-color: color-mix(in srgb, var(--color-type-reference) 40%, transparent); }
.badge.scope { text-transform: none; letter-spacing: 0; font-weight: 500; }
.when { font-size: 0.6875rem; color: var(--color-text-muted); }
.text {
  margin: 0.1875rem 0 0;
  font-size: 0.75rem;
  line-height: 1.55;
  color: var(--color-text-secondary);
  overflow-wrap: anywhere;
}
.text.is-full { white-space: pre-wrap; color: var(--color-text-primary); }
.text-toggle {
  margin-top: 0.25rem;
  padding: 0;
  background: none;
  border: none;
  font-size: 0.6875rem;
  font-family: inherit;
  color: var(--color-text-muted);
  text-decoration: underline;
  cursor: pointer;
}
.text-toggle:hover { color: var(--color-text-primary); }

.ghost-btn {
  padding: 0.375rem 0.875rem;
  font-size: 0.6875rem;
  background: transparent;
  color: var(--color-text-secondary);
  border: 1px solid var(--color-border);
  border-radius: 0.3125rem;
  cursor: pointer;
  font-family: inherit;
  white-space: nowrap;
  flex-shrink: 0;
}
.ghost-btn:hover:not(:disabled) {
  color: var(--color-text-primary);
  border-color: var(--color-border-light);
}
.ghost-btn:disabled { opacity: 0.5; cursor: not-allowed; }
.ghost-btn.sm { padding: 0.25rem 0.625rem; }
.ghost-btn.more { display: block; margin: 0.75rem auto 0; }

.error {
  margin-bottom: 0.75rem;
  padding: 0.625rem 0.875rem;
  border: 1px solid color-mix(in srgb, var(--color-health-error) 30%, transparent);
  background: color-mix(in srgb, var(--color-health-error) 8%, transparent);
  color: var(--color-health-error);
  border-radius: 0.3125rem;
  font-size: 0.75rem;
}
</style>
