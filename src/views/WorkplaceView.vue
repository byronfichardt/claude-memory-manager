<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { useRouter } from "vue-router";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useTauri } from "@/composables/useTauri";
import { useAppStore } from "@/stores/app";
import type {
  Memory,
  ProjectCount,
  UnsureItem,
  WorkplacePreview,
  WorkplaceSummary,
} from "@/types";

const router = useRouter();
const tauri = useTauri();
const app = useAppStore();

const preview = ref<WorkplacePreview | null>(null);
const summary = ref<WorkplaceSummary | null>(null);
const unsure = ref<UnsureItem[]>([]);
const loading = ref(true);
const error = ref<string | null>(null);
const busy = ref(false);
const stopping = ref(false);
const startingAnother = ref(false);
const expanded = ref<Set<string>>(new Set());

// The form
const label = ref("");
const description = ref("");
const selected = ref<Set<string>>(new Set());
const rescue = ref(false);

// True while this page is the one waiting on the sort; otherwise a sort
// started before the page was opened is followed by polling.
let ownsRun = false;
let unlisten: UnlistenFn | null = null;
let poll: ReturnType<typeof setInterval> | null = null;

type Mode = "form" | "sorting" | "done";
const mode = computed<Mode>(() => {
  const s = summary.value;
  if (!s || s.move.status === "undone" || startingAnother.value) return "form";
  return s.move.status === "running" ? "sorting" : "done";
});

interface Group {
  parent: string;
  repos: ProjectCount[];
  count: number;
}

const groups = computed<Group[]>(() => {
  const byParent = new Map<string, ProjectCount[]>();
  for (const p of preview.value?.projects ?? []) {
    byParent.set(p.parent, [...(byParent.get(p.parent) ?? []), p]);
  }
  return [...byParent.entries()]
    .map(([parent, repos]) => ({
      parent,
      repos: [...repos].sort((a, b) => b.count - a.count),
      count: repos.reduce((sum, r) => sum + r.count, 0),
    }))
    .sort((a, b) => b.count - a.count);
});

function groupState(g: Group): "all" | "some" | "none" {
  const n = g.repos.filter((r) => selected.value.has(r.project)).length;
  if (n === 0) return "none";
  return n === g.repos.length ? "all" : "some";
}

function toggleGroup(g: Group) {
  const next = new Set(selected.value);
  const turnOn = groupState(g) !== "all";
  for (const r of g.repos) {
    if (turnOn) next.add(r.project);
    else next.delete(r.project);
  }
  selected.value = next;
}

function toggleRepo(project: string) {
  const next = new Set(selected.value);
  if (next.has(project)) next.delete(project);
  else next.add(project);
  selected.value = next;
}

const inRepos = computed(() =>
  (preview.value?.projects ?? [])
    .filter((p) => selected.value.has(p.project))
    .reduce((sum, p) => sum + p.count, 0),
);
const archivedAtOnce = computed(() => (rescue.value ? 0 : inRepos.value));
const forClaude = computed(
  () => (preview.value?.unscoped ?? 0) + (rescue.value ? inRepos.value : 0),
);
const claudeCalls = computed(() =>
  Math.ceil(forClaude.value / (preview.value?.batch_size ?? 25)),
);
const canStart = computed(
  () =>
    label.value.trim().length > 0 &&
    !busy.value &&
    (selected.value.size > 0 || (preview.value?.unscoped ?? 0) > 0),
);

const decided = computed(() => {
  const c = summary.value?.counts;
  return c ? c.archived + c.kept + c.unsure : 0;
});
const progressPercent = computed(() => {
  const total = decided.value + (summary.value?.pending ?? 0);
  return total === 0 ? 100 : Math.round((decided.value / total) * 100);
});

const numberFormat = new Intl.NumberFormat();
function n(value: number): string {
  return numberFormat.format(value);
}
function plural(count: number, one: string, many: string): string {
  return count === 1 ? one : many;
}

async function loadPreview() {
  preview.value = await tauri.workplacePreview();
}

async function loadUnsure() {
  const s = summary.value;
  unsure.value = s && s.move.status === "done" ? await tauri.workplaceUnsure(s.move.id) : [];
}

async function refresh() {
  summary.value = await tauri.workplaceLatest();
  await loadUnsure();
}

/** The dashboard's own counts and topic list change whenever a move does. */
function refreshDashboard() {
  app.loadStatus();
  app.loadTopics();
}

async function start() {
  if (!canStart.value) return;
  busy.value = true;
  error.value = null;
  try {
    summary.value = await tauri.workplaceStart(
      label.value,
      description.value,
      [...selected.value],
      rescue.value,
    );
    startingAnother.value = false;
    refreshDashboard();
  } catch (e) {
    error.value = String(e);
    busy.value = false;
    return;
  }
  busy.value = false;
  sort();
}

async function sort() {
  const s = summary.value;
  if (!s || ownsRun) return;
  ownsRun = true;
  stopping.value = false;
  error.value = null;
  summary.value = { ...s, active: true, errors: [] };
  try {
    summary.value = await tauri.workplaceRun(s.move.id);
    await loadUnsure();
  } catch (e) {
    error.value = String(e);
    await refresh().catch(() => {});
  } finally {
    ownsRun = false;
    stopping.value = false;
    refreshDashboard();
    loadPreview().catch(() => {});
  }
}

async function stop() {
  stopping.value = true;
  await tauri.workplaceStop();
}

async function undo() {
  const s = summary.value;
  if (!s) return;
  const count = s.counts.archived;
  const ok = confirm(
    `Undo the move away from ${s.move.label}? The ${n(count)} ${plural(count, "memory", "memories")} it archived ${plural(count, "goes", "go")} back into recall.`,
  );
  if (!ok) return;
  busy.value = true;
  error.value = null;
  try {
    await tauri.workplaceUndo(s.move.id);
    label.value = s.move.label;
    description.value = s.move.description;
    await refresh();
    await loadPreview();
    refreshDashboard();
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function settle(ids: string[], archive: boolean) {
  const s = summary.value;
  if (!s || ids.length === 0) return;
  error.value = null;
  try {
    summary.value = await tauri.workplaceSettle(s.move.id, ids, archive);
    unsure.value = unsure.value.filter((u) => !ids.includes(u.memory.id));
    if (archive) refreshDashboard();
  } catch (e) {
    error.value = String(e);
  }
}

function settleAll(archive: boolean) {
  settle(
    unsure.value.map((u) => u.memory.id),
    archive,
  );
}

function startAnother() {
  label.value = "";
  description.value = "";
  selected.value = new Set();
  rescue.value = false;
  startingAnother.value = true;
  loadPreview().catch(() => {});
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
  return text.length > 240 ? `${text.slice(0, 240)}…` : text;
}

function goSettings() {
  router.push({ name: "settings" });
}

function browseArchived() {
  router.push({ name: "archive", query: summary.value ? { move: summary.value.move.id } : {} });
}

onMounted(async () => {
  try {
    await Promise.all([loadPreview(), refresh()]);
  } catch (e) {
    error.value = String(e);
  } finally {
    loading.value = false;
  }

  unlisten = await listen<WorkplaceSummary>("workplace:progress", (event) => {
    if (summary.value && event.payload.move.id === summary.value.move.id) {
      summary.value = event.payload;
    }
  });

  poll = setInterval(() => {
    if (summary.value?.active && !ownsRun) refresh().catch(() => {});
  }, 3000);
});

onUnmounted(() => {
  unlisten?.();
  if (poll) clearInterval(poll);
});
</script>

<template>
  <div class="page">
    <div class="page-head">
      <button class="back-link" @click="goSettings">
        <span class="back-arrow" aria-hidden="true">←</span>
        Settings
      </button>
      <h1 class="page-title">Changing workplace</h1>
      <p class="page-lede">
        Memories about one employer's systems mislead Claude at the next. This
        archives the ones that only applied there, keeps what is about you, and
        asks you only about the few it cannot place. Archived memories are kept
        and can be restored, one at a time or all at once.
      </p>
    </div>

    <div v-if="loading" class="quiet">Loading…</div>

    <!-- The form -->
    <template v-else-if="mode === 'form'">
      <div v-if="summary?.move.status === 'undone' && !startingAnother" class="notice">
        The move away from {{ summary.move.label }} was undone. Everything it
        archived is back in recall.
      </div>

      <div v-if="preview && preview.live === 0" class="card muted">
        <div class="label">Nothing to sort</div>
        <p class="sub">There are no live memories in the store.</p>
      </div>

      <template v-else-if="preview">
        <section class="section">
          <h2 class="section-title">The workplace you left</h2>
          <div class="card">
            <label class="field">
              <span class="label">Name</span>
              <input
                v-model="label"
                class="text-input"
                type="text"
                placeholder="The company or team"
                maxlength="80"
              />
            </label>
            <label class="field">
              <span class="label">What it was <span class="optional">optional</span></span>
              <input
                v-model="description"
                class="text-input"
                type="text"
                placeholder="What it built, and with what: products, stack, internal tools"
                maxlength="300"
              />
              <span class="sub">
                A line of context helps Claude recognise memories about it that
                name no repository.
              </span>
            </label>
          </div>
        </section>

        <section class="section">
          <h2 class="section-title">Its repositories</h2>
          <div v-if="groups.length === 0" class="card muted">
            <p class="sub">No memory in the store is tied to a repository.</p>
          </div>
          <div v-for="g in groups" :key="g.parent" class="card repo-group">
            <label class="check-row group-row">
              <input
                type="checkbox"
                :checked="groupState(g) === 'all'"
                :indeterminate.prop="groupState(g) === 'some'"
                @change="toggleGroup(g)"
              />
              <code class="group-path">{{ g.parent || "(no folder)" }}</code>
              <span class="row-count">{{ n(g.count) }}</span>
            </label>
            <label v-for="r in g.repos" :key="r.project" class="check-row repo-row">
              <input
                type="checkbox"
                :checked="selected.has(r.project)"
                @change="toggleRepo(r.project)"
              />
              <span class="repo-name">{{ r.name }}</span>
              <span class="row-count">{{ n(r.count) }}</span>
            </label>
          </div>

          <div v-if="groups.length > 0" class="card">
            <div class="row">
              <div class="row-main">
                <div class="label">Keep general lessons from these repositories</div>
                <p class="sub">
                  Off, every memory in a ticked repository is archived straight
                  away. On, Claude reads them first and keeps the ones that
                  would hold in any codebase, making them apply to all projects.
                  That takes longer.
                </p>
              </div>
              <button
                class="toggle"
                :class="{ 'is-on': rescue }"
                :aria-pressed="rescue"
                aria-label="Keep general lessons from these repositories"
                @click="rescue = !rescue"
              >
                <span class="toggle-knob"></span>
              </button>
            </div>
          </div>
        </section>

        <section class="section">
          <h2 class="section-title">What will happen</h2>
          <div class="card">
            <ul class="plan">
              <li>
                <span class="num">{{ n(archivedAtOnce) }}</span>
                {{ plural(archivedAtOnce, "memory", "memories") }} in
                {{ n(selected.size) }} {{ plural(selected.size, "repository", "repositories") }}
                archived straight away.
              </li>
              <li>
                <span class="num">{{ n(forClaude) }}</span>
                {{ plural(forClaude, "memory", "memories") }} sorted by Claude,
                in about <span class="num">{{ n(claudeCalls) }}</span>
                {{ plural(claudeCalls, "call", "calls") }}, a few at a time. You
                can stop and resume.
              </li>
              <li>Memories in repositories you did not tick are not touched.</li>
            </ul>
            <div class="actions">
              <button class="primary-btn" :disabled="!canStart" @click="start">
                {{ busy ? "Starting…" : "Retire these memories" }}
              </button>
              <button v-if="startingAnother" class="ghost-btn" @click="startingAnother = false">
                Cancel
              </button>
            </div>
          </div>
        </section>
      </template>
    </template>

    <!-- Sorting, or stopped part-way -->
    <template v-else-if="mode === 'sorting' && summary">
      <section class="section">
        <h2 class="section-title">Leaving {{ summary.move.label }}</h2>
        <div class="card">
          <div class="row">
            <div class="row-main">
              <div class="label status-label">
                <span v-if="summary.active" class="spinner" aria-hidden="true"></span>
                <template v-if="summary.active">
                  {{ stopping ? "Stopping after the batches in flight…" : "Claude is sorting…" }}
                </template>
                <template v-else>Stopped part-way</template>
              </div>
              <p class="sub">
                <span class="num">{{ n(decided) }}</span> decided,
                <span class="num">{{ n(summary.pending) }}</span> to go.
                <template v-if="summary.active">
                  You can leave this page; sorting carries on while the app is open.
                </template>
              </p>
            </div>
            <div class="button-group">
              <button
                v-if="summary.active"
                class="ghost-btn"
                :disabled="stopping"
                @click="stop"
              >
                Stop
              </button>
              <template v-else>
                <button class="ghost-btn" :disabled="busy" @click="undo">Undo</button>
                <button class="primary-btn" :disabled="busy" @click="sort">Resume</button>
              </template>
            </div>
          </div>
          <div class="progress-wrap">
            <div class="progress" :style="{ width: `${progressPercent}%` }"></div>
          </div>
          <div class="tally">
            <span><span class="num">{{ n(summary.counts.archived) }}</span> archived</span>
            <span class="sep">·</span>
            <span><span class="num">{{ n(summary.counts.kept) }}</span> kept</span>
            <span class="sep">·</span>
            <span><span class="num">{{ n(summary.counts.unsure) }}</span> for you to decide</span>
          </div>
        </div>
      </section>
    </template>

    <!-- Finished -->
    <template v-else-if="mode === 'done' && summary">
      <section class="section">
        <h2 class="section-title">Left {{ summary.move.label }}</h2>
        <div class="stats">
          <div class="stat">
            <div class="stat-num">{{ n(summary.counts.archived) }}</div>
            <div class="stat-label">archived</div>
          </div>
          <div class="stat">
            <div class="stat-num">{{ n(summary.counts.kept) }}</div>
            <div class="stat-label">kept</div>
          </div>
          <div class="stat" :class="{ 'needs-you': summary.counts.unsure > 0 }">
            <div class="stat-num">{{ n(summary.counts.unsure) }}</div>
            <div class="stat-label">for you to decide</div>
          </div>
        </div>
        <p v-if="summary.counts.rescued > 0" class="sub after-stats">
          <span class="num">{{ n(summary.counts.rescued) }}</span> of the kept
          {{ plural(summary.counts.rescued, "memory was", "memories were") }} a general lesson
          from one of its repositories and now {{ plural(summary.counts.rescued, "applies", "apply") }}
          to all projects.
        </p>
      </section>

      <section v-if="unsure.length > 0" class="section">
        <div class="section-head">
          <h2 class="section-title">Your call</h2>
          <div class="button-group">
            <button class="ghost-btn sm" @click="settleAll(false)">Keep all</button>
            <button class="ghost-btn sm danger" @click="settleAll(true)">Archive all</button>
          </div>
        </div>
        <p class="sub before-list">
          Claude could not tell whether these applied only at
          {{ summary.move.label }}. They stay in recall until you decide.
        </p>
        <div v-for="u in unsure" :key="u.memory.id" class="card unsure-card">
          <div class="badges">
            <span class="badge" :class="`type-${u.memory.memory_type ?? 'none'}`">{{ kindLabel(u.memory) }}</span>
            <span class="badge scope">{{ scopeLabel(u.memory) }}</span>
          </div>
          <div class="label unsure-title">{{ u.memory.title }}</div>
          <p class="unsure-text" :class="{ 'is-full': expanded.has(u.memory.id) }">
            {{ expanded.has(u.memory.id) ? u.memory.content : summaryOf(u.memory) }}
          </p>
          <button
            v-if="u.memory.content.length > summaryOf(u.memory).length || u.memory.description"
            class="text-toggle"
            @click="toggleExpanded(u.memory.id)"
          >
            {{ expanded.has(u.memory.id) ? "Show less" : "Show the full memory" }}
          </button>
          <p v-if="u.reason" class="reason">
            <span class="reason-label">Why it is unclear</span>
            {{ u.reason }}
          </p>
          <div class="actions">
            <button class="ghost-btn sm" @click="settle([u.memory.id], false)">Keep</button>
            <button class="ghost-btn sm danger" @click="settle([u.memory.id], true)">Archive</button>
          </div>
        </div>
      </section>

      <section class="section">
        <h2 class="section-title">Next</h2>
        <div class="card">
          <div class="row">
            <div class="row-main">
              <div class="label">See what was archived</div>
              <p class="sub">Search it, and restore anything that should have stayed.</p>
            </div>
            <button class="ghost-btn sm" @click="browseArchived">Browse…</button>
          </div>
        </div>
        <div class="card">
          <div class="row">
            <div class="row-main">
              <div class="label">Taking your memories to a new machine?</div>
              <p class="sub">
                Export with <strong>Live only</strong> in Settings, so what was
                archived here never reaches it.
              </p>
            </div>
            <button class="ghost-btn sm" @click="goSettings">Settings…</button>
          </div>
        </div>
        <div class="card">
          <div class="row">
            <div class="row-main">
              <div class="label">Undo this move</div>
              <p class="sub">Puts every memory it archived back into recall.</p>
            </div>
            <button class="ghost-btn sm danger" :disabled="busy" @click="undo">Undo…</button>
          </div>
        </div>
        <div class="card">
          <div class="row">
            <div class="row-main">
              <div class="label">Left another workplace too?</div>
              <p class="sub">Starting another move leaves this one as it is.</p>
            </div>
            <button class="ghost-btn sm" @click="startAnother">Start another…</button>
          </div>
        </div>
      </section>
    </template>

    <div v-if="error" class="error">{{ error }}</div>
    <div v-if="summary?.errors.length && mode !== 'form'" class="error">
      Some batches failed and were left for the next run:
      <ul>
        <li v-for="(e, i) in summary.errors" :key="i">{{ e }}</li>
      </ul>
    </div>
  </div>
</template>

<style scoped>
.page {
  max-width: 42rem;
  margin: 0 auto;
  padding: 1.5rem 1.5rem 3rem;
}
.page-head { margin-bottom: 1.75rem; }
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
.quiet { font-size: 0.8125rem; color: var(--color-text-muted); }

.section { margin-bottom: 2rem; }
.section-title {
  margin: 0 0 0.625rem;
  font-size: 0.6875rem;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.08em;
  color: var(--color-text-muted);
}
.section-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 1rem;
  margin-bottom: 0.625rem;
}
.section-head .section-title { margin: 0; }

.card {
  border: 1px solid var(--color-border);
  background: var(--color-surface-alt);
  border-radius: 0.5rem;
  padding: 0.875rem 1rem;
  margin-bottom: 0.375rem;
}
.card.muted { background: transparent; border-style: dashed; }
.row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 1rem;
}
.row-main { min-width: 0; flex: 1; }
.label {
  font-size: 0.8125rem;
  font-weight: 500;
  color: var(--color-text-primary);
}
.sub {
  margin: 0.1875rem 0 0;
  font-size: 0.75rem;
  line-height: 1.5;
  color: var(--color-text-secondary);
}
.after-stats { margin-top: 0.625rem; }
.before-list { margin: 0 0 0.625rem; }
.num {
  color: var(--color-text-primary);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}
.sep { color: var(--color-border-light); }
.notice {
  margin-bottom: 1.25rem;
  padding: 0.625rem 0.875rem;
  border: 1px solid color-mix(in srgb, var(--color-accent) 30%, transparent);
  background: color-mix(in srgb, var(--color-accent) 8%, transparent);
  border-radius: 0.3125rem;
  font-size: 0.75rem;
  color: var(--color-text-primary);
}

/* Form */
.field { display: flex; flex-direction: column; gap: 0.3125rem; }
.field + .field { margin-top: 0.875rem; }
.optional {
  margin-left: 0.25rem;
  font-size: 0.6875rem;
  font-weight: 400;
  color: var(--color-text-muted);
}
.text-input {
  width: 100%;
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

.repo-group { padding: 0.375rem 0; }
.check-row {
  display: flex;
  align-items: center;
  gap: 0.625rem;
  padding: 0.375rem 1rem;
  font-size: 0.8125rem;
  cursor: pointer;
}
.check-row:hover { background: var(--color-surface-hover); }
.check-row input { accent-color: var(--color-accent); margin: 0; flex-shrink: 0; }
.group-row { border-bottom: 1px solid var(--color-border); padding-bottom: 0.5rem; margin-bottom: 0.1875rem; }
.repo-row { padding-left: 2.25rem; }
.group-path {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: ui-monospace, "SF Mono", Menlo, monospace;
  font-size: 0.6875rem;
  color: var(--color-text-secondary);
}
.repo-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--color-text-primary);
}
.row-count {
  font-size: 0.75rem;
  font-variant-numeric: tabular-nums;
  color: var(--color-text-secondary);
}

.plan {
  margin: 0;
  padding-left: 1.125rem;
  list-style: disc;
  font-size: 0.75rem;
  line-height: 1.7;
  color: var(--color-text-secondary);
}
.actions { display: flex; gap: 0.5rem; margin-top: 0.75rem; }
.button-group { display: flex; gap: 0.5rem; flex-shrink: 0; align-items: center; }

.primary-btn {
  display: inline-flex;
  align-items: center;
  padding: 0.375rem 0.875rem;
  font-size: 0.6875rem;
  font-weight: 500;
  background: var(--color-accent);
  color: #1a1410;
  border: 1px solid transparent;
  border-radius: 0.3125rem;
  cursor: pointer;
  font-family: inherit;
}
.primary-btn:hover:not(:disabled) { background: var(--color-accent-hover); }
.primary-btn:disabled { opacity: 0.5; cursor: not-allowed; }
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
}
.ghost-btn:hover:not(:disabled) {
  color: var(--color-text-primary);
  border-color: var(--color-border-light);
}
.ghost-btn:disabled { opacity: 0.5; cursor: not-allowed; }
.ghost-btn.sm { padding: 0.25rem 0.625rem; }
.ghost-btn.danger:hover:not(:disabled) {
  color: var(--color-health-error);
  border-color: color-mix(in srgb, var(--color-health-error) 40%, transparent);
}

.toggle {
  position: relative;
  width: 2.25rem;
  height: 1.25rem;
  border-radius: 999px;
  background: var(--color-surface);
  border: 1px solid var(--color-border);
  cursor: pointer;
  flex-shrink: 0;
  padding: 0;
}
.toggle.is-on { background: var(--color-accent); border-color: var(--color-accent); }
.toggle-knob {
  position: absolute;
  top: 1px;
  left: 1px;
  width: 1rem;
  height: 1rem;
  background: var(--color-text-secondary);
  border-radius: 50%;
  transition: transform 0.18s ease, background 0.15s ease;
}
.toggle.is-on .toggle-knob { transform: translateX(1rem); background: #1a1410; }

/* Sorting */
.status-label { display: flex; align-items: center; gap: 0.5rem; }
.spinner {
  display: inline-block;
  width: 0.75rem;
  height: 0.75rem;
  border: 1.5px solid var(--color-border-light);
  border-top-color: var(--color-accent);
  border-radius: 50%;
  animation: spin 0.7s linear infinite;
  flex-shrink: 0;
}
@keyframes spin { to { transform: rotate(360deg); } }
.progress-wrap {
  height: 3px;
  margin: 0.875rem 0 0.625rem;
  background: var(--color-border);
  border-radius: 2px;
  overflow: hidden;
}
.progress {
  height: 100%;
  background: var(--color-accent);
  border-radius: 2px;
  transition: width 0.4s ease;
}
.tally {
  display: flex;
  flex-wrap: wrap;
  gap: 0.5rem;
  font-size: 0.75rem;
  color: var(--color-text-secondary);
}

/* Finished */
.stats { display: grid; grid-template-columns: repeat(3, 1fr); gap: 0.375rem; }
.stat {
  border: 1px solid var(--color-border);
  background: var(--color-surface-alt);
  border-radius: 0.5rem;
  padding: 0.75rem 1rem;
}
.stat-num {
  font-size: 1.375rem;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  color: var(--color-text-primary);
  letter-spacing: -0.01em;
}
.stat-label { font-size: 0.6875rem; color: var(--color-text-secondary); }
.stat.needs-you { border-color: color-mix(in srgb, var(--color-accent) 45%, var(--color-border)); }
.stat.needs-you .stat-num { color: var(--color-accent); }

.unsure-card { padding-bottom: 0.75rem; }
.badges { display: flex; flex-wrap: wrap; gap: 0.375rem; margin-bottom: 0.4375rem; }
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
.unsure-title { line-height: 1.4; }
.unsure-text {
  margin: 0.25rem 0 0;
  font-size: 0.75rem;
  line-height: 1.55;
  color: var(--color-text-secondary);
}
.unsure-text.is-full { white-space: pre-wrap; color: var(--color-text-primary); }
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
.reason {
  margin: 0.5rem 0 0;
  padding: 0.4375rem 0.625rem;
  border-left: 2px solid var(--color-accent-muted);
  background: color-mix(in srgb, var(--color-accent) 6%, transparent);
  border-radius: 0.1875rem;
  font-size: 0.75rem;
  line-height: 1.5;
  color: var(--color-text-primary);
}
.reason-label {
  display: block;
  font-size: 0.625rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: var(--color-text-muted);
}

.error {
  margin-top: 0.75rem;
  padding: 0.625rem 0.875rem;
  border: 1px solid color-mix(in srgb, var(--color-health-error) 30%, transparent);
  background: color-mix(in srgb, var(--color-health-error) 8%, transparent);
  color: var(--color-health-error);
  border-radius: 0.3125rem;
  font-size: 0.75rem;
  word-break: break-word;
}
.error ul { margin: 0.375rem 0 0; padding-left: 1rem; }
</style>
