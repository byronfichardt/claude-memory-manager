<script setup lang="ts">
import { ref, computed, onMounted, watch } from "vue";
import { useAppStore } from "@/stores/app";
import { useTauri } from "@/composables/useTauri";
import type { DreamProposal, Memory } from "@/types";

const app = useAppStore();
const tauri = useTauri();
const expanded = ref<Set<string>>(new Set());
const conflictMemories = ref<Record<string, Memory | null>>({});
const explaining = ref(false);
const explainError = ref<string | null>(null);

interface ConflictCheck {
  real_conflict: boolean;
  disagreement: string;
  says: Record<string, string>;
}

onMounted(() => {
  // Reload proposals when entering the view (catches proposals from a run
  // that completed while we were on another page)
  app.loadDreamProposals();
});

async function apply(proposal: DreamProposal) {
  try {
    await app.applyDreamProposal(proposal.id);
  } catch (e) {
    // error surfaces via store
  }
}

async function dismiss(proposal: DreamProposal) {
  try {
    await app.dismissDreamProposal(proposal.id);
  } catch (e) {
    // error surfaces via store
  }
}

async function keep(proposal: DreamProposal, keepId: string) {
  try {
    await app.resolveConflictProposal(proposal.id, keepId);
  } catch (e) {
    // error surfaces via store
  }
}

function conflictSides(p: DreamProposal): string[] {
  return [p.related_memory_id, p.target_memory_id].filter((id): id is string => !!id);
}

async function loadConflictMemories(proposals: DreamProposal[]) {
  const missing = proposals
    .flatMap(conflictSides)
    .filter((id) => !(id in conflictMemories.value));
  const fetched = await Promise.allSettled(missing.map((id) => tauri.fetchMemory(id)));
  missing.forEach((id, i) => {
    const result = fetched[i];
    if (result.status === "fulfilled") conflictMemories.value[id] = result.value;
  });
}

async function applyAll() {
  for (const p of newProposals.value) {
    await app.applyDreamProposal(p.id);
  }
}

async function dismissAll() {
  for (const p of [...newProposals.value, ...staleProposals.value]) {
    await app.dismissDreamProposal(p.id);
  }
}

function toggleExpanded(id: string) {
  if (expanded.value.has(id)) {
    expanded.value.delete(id);
  } else {
    expanded.value.add(id);
  }
}

const newProposals = computed(() =>
  app.dreamProposals.filter((p) => p.proposal_type === "new"),
);
const staleProposals = computed(() =>
  app.dreamProposals.filter((p) => p.proposal_type === "stale"),
);

const conflictProposals = computed(() =>
  app.dreamProposals.filter((p) => p.proposal_type === "conflict"),
);

const abstractProposals = computed(() =>
  app.dreamProposals.filter((p) => p.proposal_type === "abstract"),
);

function sourcesOf(p: DreamProposal): string[] {
  return p.source_ids ?? [];
}

function liveSources(p: DreamProposal): Memory[] {
  return sourcesOf(p)
    .map((id) => conflictMemories.value[id])
    .filter((m): m is Memory => !!m && !m.archived_at);
}

// Source memories share the conflict cache: both only need a memory by id.
watch(abstractProposals, async (proposals) => {
  const missing = proposals.flatMap(sourcesOf).filter((id) => !(id in conflictMemories.value));
  const fetched = await Promise.allSettled(missing.map((id) => tauri.fetchMemory(id)));
  missing.forEach((id, i) => {
    const result = fetched[i];
    if (result.status === "fulfilled") conflictMemories.value[id] = result.value;
  });
}, { immediate: true });

watch(conflictProposals, (proposals) => {
  loadConflictMemories(proposals);
  explainConflicts(proposals);
}, { immediate: true });

async function explainConflicts(proposals: DreamProposal[]) {
  if (explaining.value || explainError.value || !proposals.some((p) => !p.content)) return;
  explaining.value = true;
  try {
    await tauri.explainConflictProposals();
    await app.loadDreamProposals();
  } catch (e) {
    explainError.value = String(e);
  } finally {
    explaining.value = false;
  }
}

function conflictCheck(p: DreamProposal): ConflictCheck | null {
  if (!p.content) return null;
  try {
    return JSON.parse(p.content) as ConflictCheck;
  } catch {
    return null;
  }
}

function newerSide(p: DreamProposal): string | null {
  const [a, b] = conflictSides(p).map((id) => conflictMemories.value[id]);
  if (!a || !b || a.created_at === b.created_at) return null;
  return a.created_at > b.created_at ? a.id : b.id;
}

function sideLabel(p: DreamProposal, sideId: string): string {
  return conflictSides(p)[0] === sideId ? "left" : "right";
}

const dateFormat = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", year: "numeric" });
const relativeFormat = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });

function formatDate(seconds: number): string {
  return dateFormat.format(new Date(seconds * 1000));
}

function timeAgo(seconds: number): string {
  const days = Math.round((seconds * 1000 - Date.now()) / 86_400_000);
  if (Math.abs(days) < 1) return "today";
  if (Math.abs(days) < 30) return relativeFormat.format(days, "day");
  if (Math.abs(days) < 365) return relativeFormat.format(Math.round(days / 30), "month");
  return relativeFormat.format(Math.round(days / 365), "year");
}

function sameDay(a: number, b: number): boolean {
  return formatDate(a) === formatDate(b);
}

function scopeLabel(m: Memory): string {
  return m.project ? m.project.split("/").filter(Boolean).pop() ?? m.project : "all projects";
}

function summaryOf(m: Memory): string {
  return m.description || m.content.split(/(?<=[.!?])\s/)[0];
}

const memoryTypeLabel: Record<string, string> = {
  feedback: "feedback",
  project: "project",
  user: "user",
  reference: "reference",
};
</script>

<template>
  <div class="dream-view">
    <!-- Header -->
    <div class="dream-header">
      <div class="dream-title-row">
        <div class="dream-title">
          <svg viewBox="0 0 16 16" fill="currentColor" class="dream-icon">
            <path d="M8 1a.5.5 0 01.5.5v1a.5.5 0 01-1 0v-1A.5.5 0 018 1zM4.5 3.086a.5.5 0 01.707 0l.707.707a.5.5 0 01-.707.707l-.707-.707a.5.5 0 010-.707zm7 0a.5.5 0 010 .707l-.707.707a.5.5 0 11-.707-.707l.707-.707a.5.5 0 01.707 0zM8 5a3 3 0 100 6 3 3 0 000-6zm-5 3a.5.5 0 01.5-.5h1a.5.5 0 010 1h-1A.5.5 0 013 8zm9 0a.5.5 0 01.5-.5h1a.5.5 0 010 1h-1A.5.5 0 0112 8zm-7.207 3.793a.5.5 0 010 .707l-.707.707a.5.5 0 01-.707-.707l.707-.707a.5.5 0 01.707 0zm8.414 0a.5.5 0 01.707 0l.707.707a.5.5 0 01-.707.707l-.707-.707a.5.5 0 010-.707zM7.5 13a.5.5 0 011 0v1a.5.5 0 01-1 0v-1z"/>
          </svg>
          <span>Dreaming</span>
        </div>
        <button
          class="dream-btn"
          :class="{ 'is-running': app.dreaming }"
          :disabled="app.dreaming"
          @click="app.runDream()"
        >
          <span v-if="app.dreaming" class="btn-spinner" aria-hidden="true"></span>
          <span>{{ app.dreaming ? app.dreamProgress?.message ?? "Dreaming…" : "Dream now" }}</span>
        </button>
      </div>

      <p class="dream-description">
        Reviews your recent Claude Code sessions, mines patterns and facts not yet in memory, and flags entries that may be outdated. Contradicting memories found while organizing wait here for you to pick one.
      </p>

      <!-- Progress bar -->
      <div v-if="app.dreaming" class="progress-bar-wrap">
        <div
          class="progress-bar"
          :style="{
            width: app.dreamProgress && app.dreamProgress.total > 0
              ? `${(app.dreamProgress.current / app.dreamProgress.total) * 100}%`
              : '20%',
          }"
        ></div>
      </div>

      <!-- Last run summary -->
      <div v-if="app.lastDreamReport && !app.dreaming" class="run-summary">
        <span class="summary-item">
          <span class="summary-num">{{ app.lastDreamReport.transcripts_reviewed }}</span> sessions reviewed
        </span>
        <span class="summary-dot">·</span>
        <span class="summary-item">
          <span class="summary-num">{{ app.lastDreamReport.new_proposals }}</span> new proposals
        </span>
        <span class="summary-dot">·</span>
        <span class="summary-item">
          <span class="summary-num">{{ app.lastDreamReport.stale_flags }}</span> stale flags
        </span>
        <template v-if="app.lastDreamReport.errors.length > 0">
          <span class="summary-dot">·</span>
          <span class="summary-item summary-err">
            {{ app.lastDreamReport.errors.length }} error{{ app.lastDreamReport.errors.length === 1 ? '' : 's' }}
          </span>
        </template>
      </div>

      <!-- Error -->
      <div v-if="app.dreamError" class="dream-error">{{ app.dreamError }}</div>
    </div>

    <!-- Running state (navigated back mid-run) -->
    <div v-if="app.dreaming" class="running-state">
      <span class="running-spinner" aria-hidden="true"></span>
      <span>{{ app.dreamProgress?.message ?? "Dreaming…" }}</span>
    </div>

    <!-- Empty state -->
    <div v-else-if="app.dreamProposals.length === 0" class="empty-state">
      <div class="empty-icon">
        <svg viewBox="0 0 16 16" fill="currentColor">
          <path d="M8 1a.5.5 0 01.5.5v1a.5.5 0 01-1 0v-1A.5.5 0 018 1zM4.5 3.086a.5.5 0 01.707 0l.707.707a.5.5 0 01-.707.707l-.707-.707a.5.5 0 010-.707zm7 0a.5.5 0 010 .707l-.707.707a.5.5 0 11-.707-.707l.707-.707a.5.5 0 01.707 0zM8 5a3 3 0 100 6 3 3 0 000-6zm-5 3a.5.5 0 01.5-.5h1a.5.5 0 010 1h-1A.5.5 0 013 8zm9 0a.5.5 0 01.5-.5h1a.5.5 0 010 1h-1A.5.5 0 0112 8zm-7.207 3.793a.5.5 0 010 .707l-.707.707a.5.5 0 01-.707-.707l.707-.707a.5.5 0 01.707 0zm8.414 0a.5.5 0 01.707 0l.707.707a.5.5 0 01-.707.707l-.707-.707a.5.5 0 010-.707zM7.5 13a.5.5 0 011 0v1a.5.5 0 01-1 0v-1z"/>
        </svg>
      </div>
      <p class="empty-title">Nothing pending</p>
      <p class="empty-sub">Run a dream pass to mine your recent sessions for new memories and stale entries.</p>
    </div>

    <!-- Proposals -->
    <div v-else class="proposals-wrap">

      <!-- Bulk actions -->
      <div class="bulk-row">
        <span class="bulk-count">
          {{ app.dreamProposals.length }} proposal{{ app.dreamProposals.length === 1 ? '' : 's' }} pending
        </span>
        <div class="bulk-actions">
          <button v-if="newProposals.length > 0" class="bulk-btn apply-all" @click="applyAll">
            Apply all new
          </button>
          <button
            v-if="newProposals.length + staleProposals.length > 0"
            class="bulk-btn dismiss-all"
            @click="dismissAll"
          >
            Dismiss all
          </button>
        </div>
      </div>

      <!-- Conflicts section -->
      <section v-if="conflictProposals.length > 0" class="proposal-section">
        <h2 class="section-title">
          <span class="section-dot conflict-dot"></span>
          Contradicting memories
          <span class="section-count">{{ conflictProposals.length }}</span>
        </h2>
        <div class="proposal-list">
          <div v-for="p in conflictProposals" :key="p.id" class="proposal-card">
            <template v-for="check in [conflictCheck(p)]" :key="p.id + '-check'">
              <div v-if="check" class="conflict-headline" :class="{ 'not-real': !check.real_conflict }">
                <span class="headline-label">{{ check.real_conflict ? "They disagree on" : "Probably not a real conflict" }}</span>
                {{ check.disagreement }}
              </div>
              <div v-else-if="explaining" class="conflict-headline pending">Working out what these two disagree on…</div>
              <div v-else-if="explainError" class="conflict-headline pending">Couldn't explain this conflict: {{ explainError }}</div>

              <div class="conflict-sides">
                <div v-for="sideId in conflictSides(p)" :key="sideId" class="conflict-side">
                  <template v-if="conflictMemories[sideId]">
                    <div class="side-badges">
                      <span
                        v-if="conflictMemories[sideId]!.memory_type"
                        class="type-badge"
                        :class="`type-${conflictMemories[sideId]!.memory_type}`"
                      >
                        {{ conflictMemories[sideId]!.memory_type === "feedback" ? "standing rule" : conflictMemories[sideId]!.memory_type }}
                      </span>
                      <span class="scope-badge">{{ scopeLabel(conflictMemories[sideId]!) }}</span>
                      <span v-if="newerSide(p) === sideId" class="newer-badge">Newer</span>
                    </div>
                    <div class="side-date">
                      Saved {{ formatDate(conflictMemories[sideId]!.created_at) }} · {{ timeAgo(conflictMemories[sideId]!.created_at) }}
                      <template v-if="!sameDay(conflictMemories[sideId]!.created_at, conflictMemories[sideId]!.updated_at)">
                        · updated {{ timeAgo(conflictMemories[sideId]!.updated_at) }}
                      </template>
                      · recalled {{ conflictMemories[sideId]!.access_count }}×
                    </div>
                    <span class="card-title">{{ conflictMemories[sideId]!.title }}</span>
                    <div v-if="check?.says?.[sideId]" class="side-says">
                      <span class="says-label">Says:</span> {{ check.says[sideId] }}
                    </div>
                    <div v-else class="side-summary">{{ summaryOf(conflictMemories[sideId]!) }}</div>
                    <button class="text-toggle" @click="toggleExpanded(`${p.id}:${sideId}`)">
                      {{ expanded.has(`${p.id}:${sideId}`) ? "Hide full text" : "Show full text" }}
                    </button>
                    <div v-if="expanded.has(`${p.id}:${sideId}`)" class="card-content side-content">{{ conflictMemories[sideId]!.content }}</div>
                    <button
                      class="action-btn"
                      :class="check && !check.real_conflict ? 'dismiss-btn' : 'apply-btn'"
                      @click="keep(p, sideId)"
                    >
                      Keep {{ sideLabel(p, sideId) }}, archive {{ sideLabel(p, sideId) === "left" ? "right" : "left" }}
                    </button>
                  </template>
                  <div v-else-if="sideId in conflictMemories" class="side-missing">Memory no longer exists</div>
                  <div v-else class="side-missing">Loading…</div>
                </div>
              </div>
              <div class="card-actions">
                <button
                  class="action-btn"
                  :class="check && !check.real_conflict ? 'apply-btn' : 'dismiss-btn'"
                  @click="dismiss(p)"
                >
                  Keep both
                </button>
                <span class="conflict-footnote">{{ p.reasoning }} The one you don't keep is archived and can be restored with Undo.</span>
              </div>
            </template>
          </div>
        </div>
      </section>

      <!-- General lessons drawn from episodic memories -->
      <section v-if="abstractProposals.length > 0" class="proposal-section">
        <h2 class="section-title">
          <span class="section-dot abstract-dot"></span>
          General lessons
          <span class="section-count">{{ abstractProposals.length }}</span>
        </h2>
        <p class="section-note">
          These memories each describe one ticket or task. The lesson they share would help in any later session, not only one that comes back to that ticket.
        </p>
        <div class="proposal-list">
          <div v-for="p in abstractProposals" :key="p.id" class="proposal-card abstract-card">
            <div class="card-header" @click="toggleExpanded(p.id)">
              <div class="card-meta">
                <span class="type-badge type-abstract">{{ p.reasoning.startsWith("Procedural") ? "how-to" : "lesson" }}</span>
                <span class="card-title">{{ p.title }}</span>
              </div>
              <svg class="chevron" :class="{ 'is-open': expanded.has(p.id) }" viewBox="0 0 16 16" fill="currentColor">
                <path fill-rule="evenodd" d="M4.22 6.22a.75.75 0 011.06 0L8 8.94l2.72-2.72a.75.75 0 111.06 1.06l-3.25 3.25a.75.75 0 01-1.06 0L4.22 7.28a.75.75 0 010-1.06z" clip-rule="evenodd" />
              </svg>
            </div>

            <div v-if="p.description" class="card-description">{{ p.description }}</div>

            <div v-if="expanded.has(p.id)" class="card-expanded">
              <div v-if="p.content" class="card-content">{{ p.content }}</div>
              <div class="card-reasoning">
                <span class="reasoning-label">Replaces:</span>
                <ul class="source-list">
                  <li v-for="m in liveSources(p)" :key="m.id">{{ m.title }}</li>
                </ul>
              </div>
            </div>

            <div class="card-actions">
              <button class="action-btn apply-btn" @click="apply(p)">
                Save lesson, archive {{ liveSources(p).length || sourcesOf(p).length }}
                {{ (liveSources(p).length || sourcesOf(p).length) === 1 ? "memory" : "memories" }}
              </button>
              <button class="action-btn dismiss-btn" @click="dismiss(p)">Keep as they are</button>
            </div>
          </div>
        </div>
      </section>

      <!-- New memories section -->
      <section v-if="newProposals.length > 0" class="proposal-section">
        <h2 class="section-title">
          <span class="section-dot new-dot"></span>
          New memories
          <span class="section-count">{{ newProposals.length }}</span>
        </h2>
        <div class="proposal-list">
          <div v-for="p in newProposals" :key="p.id" class="proposal-card">
            <div class="card-header" @click="toggleExpanded(p.id)">
              <div class="card-meta">
                <span class="type-badge" :class="`type-${p.memory_type}`">
                  {{ memoryTypeLabel[p.memory_type] ?? p.memory_type }}
                </span>
                <span class="card-title">{{ p.title }}</span>
              </div>
              <svg class="chevron" :class="{ 'is-open': expanded.has(p.id) }" viewBox="0 0 16 16" fill="currentColor">
                <path fill-rule="evenodd" d="M4.22 6.22a.75.75 0 011.06 0L8 8.94l2.72-2.72a.75.75 0 111.06 1.06l-3.25 3.25a.75.75 0 01-1.06 0L4.22 7.28a.75.75 0 010-1.06z" clip-rule="evenodd" />
              </svg>
            </div>

            <div v-if="p.description" class="card-description">{{ p.description }}</div>

            <div v-if="expanded.has(p.id)" class="card-expanded">
              <div v-if="p.content" class="card-content">{{ p.content }}</div>
              <div class="card-reasoning">
                <span class="reasoning-label">Why this was flagged:</span>
                {{ p.reasoning }}
              </div>
            </div>

            <div class="card-actions">
              <button class="action-btn apply-btn" @click="apply(p)">Save to memory</button>
              <button class="action-btn dismiss-btn" @click="dismiss(p)">Dismiss</button>
            </div>
          </div>
        </div>
      </section>

      <!-- Stale flags section -->
      <section v-if="staleProposals.length > 0" class="proposal-section">
        <h2 class="section-title">
          <span class="section-dot stale-dot"></span>
          Possibly stale
          <span class="section-count">{{ staleProposals.length }}</span>
        </h2>
        <div class="proposal-list">
          <div v-for="p in staleProposals" :key="p.id" class="proposal-card stale-card">
            <div class="card-header" @click="toggleExpanded(p.id)">
              <div class="card-meta">
                <span class="type-badge type-stale">stale</span>
                <span class="card-title">{{ p.title }}</span>
              </div>
              <svg class="chevron" :class="{ 'is-open': expanded.has(p.id) }" viewBox="0 0 16 16" fill="currentColor">
                <path fill-rule="evenodd" d="M4.22 6.22a.75.75 0 011.06 0L8 8.94l2.72-2.72a.75.75 0 111.06 1.06l-3.25 3.25a.75.75 0 01-1.06 0L4.22 7.28a.75.75 0 010-1.06z" clip-rule="evenodd" />
              </svg>
            </div>

            <div class="card-description">{{ p.description }}</div>

            <div v-if="expanded.has(p.id)" class="card-expanded">
              <div class="card-reasoning">
                <span class="reasoning-label">Evidence of staleness:</span>
                {{ p.reasoning }}
              </div>
            </div>

            <div class="card-actions">
              <button class="action-btn delete-btn" @click="apply(p)">Archive memory</button>
              <button class="action-btn dismiss-btn" @click="dismiss(p)">Keep it</button>
            </div>
          </div>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped>
.dream-view {
  max-width: 48rem;
  margin: 0 auto;
  padding: 1.5rem 1.25rem 4rem;
}

.dream-header {
  margin-bottom: 2rem;
}

.dream-title-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 1rem;
  margin-bottom: 0.5rem;
}

.dream-title {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  font-size: 1.125rem;
  font-weight: 600;
  color: var(--color-text-primary);
}

.dream-icon {
  width: 1.125rem;
  height: 1.125rem;
  color: var(--color-accent);
}

.dream-description {
  font-size: 0.8125rem;
  color: var(--color-text-muted);
  margin: 0 0 1rem;
  line-height: 1.5;
}

.dream-btn {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  padding: 0.375rem 0.875rem;
  background: var(--color-accent);
  color: #fff;
  border: none;
  border-radius: 0.375rem;
  font-size: 0.8125rem;
  font-weight: 500;
  cursor: pointer;
  white-space: nowrap;
  transition: opacity 0.15s;
}
.dream-btn:hover:not(:disabled) { opacity: 0.85; }
.dream-btn:disabled { opacity: 0.6; cursor: default; }
.dream-btn.is-running { background: var(--color-accent-muted); }

.btn-spinner {
  display: inline-block;
  width: 0.75rem;
  height: 0.75rem;
  border: 1.5px solid rgba(255,255,255,0.4);
  border-top-color: #fff;
  border-radius: 50%;
  animation: spin 0.7s linear infinite;
  flex-shrink: 0;
}
@keyframes spin { to { transform: rotate(360deg); } }

.progress-bar-wrap {
  height: 2px;
  background: var(--color-border);
  border-radius: 1px;
  overflow: hidden;
  margin-bottom: 0.75rem;
}
.progress-bar {
  height: 100%;
  background: var(--color-accent);
  border-radius: 1px;
  transition: width 0.4s ease;
}

.run-summary {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  font-size: 0.75rem;
  color: var(--color-text-muted);
  flex-wrap: wrap;
}
.summary-num { font-weight: 600; color: var(--color-text-primary); }
.summary-dot { color: var(--color-border); }
.summary-err { color: #e57373; }

.dream-error {
  margin-top: 0.75rem;
  padding: 0.625rem 0.875rem;
  background: color-mix(in srgb, #e57373 10%, transparent);
  border: 1px solid color-mix(in srgb, #e57373 30%, transparent);
  border-radius: 0.375rem;
  font-size: 0.8125rem;
  color: #e57373;
}

/* ── Running state ── */
.running-state {
  display: flex;
  align-items: center;
  gap: 0.75rem;
  padding: 2rem 1rem;
  justify-content: center;
  font-size: 0.875rem;
  color: var(--color-text-muted);
}
.running-spinner {
  display: inline-block;
  width: 1rem;
  height: 1rem;
  border: 2px solid var(--color-border);
  border-top-color: var(--color-accent);
  border-radius: 50%;
  animation: spin 0.7s linear infinite;
  flex-shrink: 0;
}

/* ── Empty state ── */
.empty-state {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 0.5rem;
  padding: 4rem 1rem;
  text-align: center;
}
.empty-icon { width: 2.5rem; height: 2.5rem; color: var(--color-text-muted); opacity: 0.4; }
.empty-icon svg { width: 100%; height: 100%; }
.empty-title { font-size: 0.9375rem; font-weight: 600; color: var(--color-text-primary); margin: 0; }
.empty-sub { font-size: 0.8125rem; color: var(--color-text-muted); margin: 0; max-width: 26rem; line-height: 1.5; }

/* ── Bulk row ── */
.bulk-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 1rem;
  margin-bottom: 1.25rem;
}
.bulk-count { font-size: 0.8125rem; color: var(--color-text-muted); }
.bulk-actions { display: flex; gap: 0.5rem; }
.bulk-btn {
  padding: 0.25rem 0.625rem;
  font-size: 0.75rem;
  border-radius: 0.25rem;
  border: 1px solid var(--color-border);
  background: var(--color-surface);
  color: var(--color-text-muted);
  cursor: pointer;
  transition: all 0.15s;
}
.bulk-btn:hover { color: var(--color-text-primary); border-color: var(--color-text-muted); }
.bulk-btn.apply-all:hover { color: var(--color-accent); border-color: var(--color-accent-muted); }
.bulk-btn.dismiss-all:hover { color: #e57373; border-color: color-mix(in srgb, #e57373 40%, transparent); }

/* ── Sections ── */
.proposal-section { margin-bottom: 2rem; }
.section-title {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  font-size: 0.75rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: var(--color-text-muted);
  margin: 0 0 0.75rem;
}
.section-dot { width: 0.5rem; height: 0.5rem; border-radius: 50%; flex-shrink: 0; }
.new-dot { background: var(--color-accent); }
.stale-dot { background: #e0a050; }
.abstract-dot { background: #7c9fe0; }
.conflict-dot { background: #e57373; }
.section-count { margin-left: auto; font-weight: 400; }

/* ── Proposal cards ── */
.proposal-list { display: flex; flex-direction: column; gap: 0.5rem; }

.proposal-card {
  border: 1px solid var(--color-border);
  border-radius: 0.5rem;
  background: var(--color-surface);
  overflow: hidden;
}
.stale-card { border-color: color-mix(in srgb, #e0a050 25%, var(--color-border)); }
.abstract-card { border-color: color-mix(in srgb, #7c9fe0 25%, var(--color-border)); }
.section-note { margin: -0.25rem 0 0.75rem; font-size: 0.8125rem; color: var(--color-text-muted, inherit); opacity: 0.8; }
.source-list { margin: 0.25rem 0 0; padding-left: 1.1rem; }
.source-list li { margin: 0.125rem 0; }

.card-header {
  display: flex;
  align-items: flex-start;
  gap: 0.75rem;
  padding: 0.75rem 0.875rem 0.5rem;
  cursor: pointer;
  user-select: none;
}
.card-header:hover { background: var(--color-surface-hover, rgba(255,255,255,0.03)); }

.card-meta { display: flex; align-items: baseline; gap: 0.5rem; flex: 1; flex-wrap: wrap; }

.type-badge {
  font-size: 0.6875rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.05em;
  padding: 0.1em 0.4em;
  border-radius: 0.25rem;
  flex-shrink: 0;
}
.type-feedback { background: color-mix(in srgb, #7c9ef8 15%, transparent); color: #7c9ef8; }
.type-project  { background: color-mix(in srgb, #63b3a4 15%, transparent); color: #63b3a4; }
.type-user     { background: color-mix(in srgb, #b57bfc 15%, transparent); color: #b57bfc; }
.type-reference{ background: color-mix(in srgb, #f0c060 15%, transparent); color: #f0c060; }
.type-stale    { background: color-mix(in srgb, #e0a050 15%, transparent); color: #e0a050; }
.type-abstract { background: color-mix(in srgb, #7c9fe0 15%, transparent); color: #7c9fe0; }

.card-title { font-size: 0.875rem; font-weight: 500; color: var(--color-text-primary); line-height: 1.4; }

.chevron {
  width: 1rem; height: 1rem;
  color: var(--color-text-muted);
  flex-shrink: 0;
  transition: transform 0.15s;
  margin-top: 0.1rem;
}
.chevron.is-open { transform: rotate(180deg); }

.card-description {
  padding: 0 0.875rem 0.625rem;
  font-size: 0.8125rem;
  color: var(--color-text-muted);
  line-height: 1.5;
}

.card-expanded {
  padding: 0 0.875rem 0.625rem;
  border-top: 1px solid var(--color-border);
  margin-top: 0.25rem;
}

.card-content {
  font-size: 0.8125rem;
  color: var(--color-text-primary);
  line-height: 1.6;
  white-space: pre-wrap;
  padding: 0.625rem 0;
}

.card-reasoning {
  font-size: 0.75rem;
  color: var(--color-text-muted);
  line-height: 1.5;
  padding: 0.5rem 0;
  border-top: 1px solid var(--color-border);
  margin-top: 0.25rem;
}
.reasoning-label { font-weight: 600; margin-right: 0.25rem; }

.card-actions { display: flex; gap: 0.5rem; padding: 0.5rem 0.875rem 0.75rem; }

.action-btn {
  padding: 0.3125rem 0.75rem;
  font-size: 0.8125rem;
  border-radius: 0.375rem;
  border: 1px solid var(--color-border);
  background: transparent;
  cursor: pointer;
  transition: all 0.15s;
  font-weight: 500;
}
.apply-btn { color: var(--color-accent); border-color: color-mix(in srgb, var(--color-accent) 40%, transparent); }
.apply-btn:hover { background: color-mix(in srgb, var(--color-accent) 12%, transparent); }
.delete-btn { color: #e57373; border-color: color-mix(in srgb, #e57373 40%, transparent); }
.delete-btn:hover { background: color-mix(in srgb, #e57373 12%, transparent); }
.dismiss-btn { color: var(--color-text-muted); }
.dismiss-btn:hover { color: var(--color-text-primary); border-color: var(--color-text-muted); }

.conflict-sides {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(14rem, 1fr));
  gap: 0.5rem;
  margin: 0.625rem 0;
}
.conflict-side {
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
  padding: 0.625rem;
  border: 1px solid var(--color-border);
  border-radius: 0.375rem;
}
.conflict-side .action-btn { align-self: flex-start; margin-top: auto; }
.side-content { max-height: 10rem; overflow-y: auto; }
.conflict-headline {
  font-size: 0.875rem;
  line-height: 1.5;
  color: var(--color-text-primary);
  padding: 0.625rem 0.75rem;
  border-left: 3px solid #e57373;
  background: color-mix(in srgb, #e57373 8%, transparent);
  border-radius: 0.25rem;
}
.conflict-headline.not-real {
  border-left-color: var(--color-accent);
  background: color-mix(in srgb, var(--color-accent) 8%, transparent);
}
.conflict-headline.pending { border-left-color: var(--color-border); background: none; color: var(--color-text-muted); }
.headline-label { display: block; font-size: 0.6875rem; font-weight: 600; letter-spacing: 0.06em; text-transform: uppercase; color: var(--color-text-muted); margin-bottom: 0.125rem; }
.side-badges { display: flex; flex-wrap: wrap; align-items: center; gap: 0.375rem; }
.scope-badge, .newer-badge {
  font-size: 0.6875rem;
  padding: 0.125rem 0.4375rem;
  border-radius: 0.25rem;
  border: 1px solid var(--color-border);
  color: var(--color-text-muted);
}
.newer-badge { color: var(--color-accent); border-color: color-mix(in srgb, var(--color-accent) 40%, transparent); font-weight: 600; }
.side-date { font-size: 0.75rem; color: var(--color-text-muted); }
.side-says, .side-summary { font-size: 0.8125rem; line-height: 1.5; color: var(--color-text-primary); }
.says-label { color: var(--color-text-muted); font-weight: 600; }
.text-toggle {
  align-self: flex-start;
  background: none;
  border: none;
  padding: 0;
  font-size: 0.75rem;
  color: var(--color-text-muted);
  cursor: pointer;
  text-decoration: underline;
}
.text-toggle:hover { color: var(--color-text-primary); }
.conflict-footnote { font-size: 0.75rem; color: var(--color-text-muted); align-self: center; }
.side-missing { font-size: 0.8125rem; color: var(--color-text-muted); }
</style>
