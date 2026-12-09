<script setup lang="ts">
import { ref, computed, markRaw, onMounted, onUnmounted, watch } from "vue";
import { useRouter } from "vue-router";
import { useAppStore } from "@/stores/app";
import { useTauri } from "@/composables/useTauri";
import { getVersion } from "@tauri-apps/api/app";
import { save, open } from "@tauri-apps/plugin-dialog";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import type {
  UninstallReport,
  ExportSummary,
  ImportReport,
  ImportMode,
  EmbeddingStatus,
  AuthStatus,
  LaunchAtLogin,
} from "@/types";

const router = useRouter();
const app = useAppStore();
const tauri = useTauri();

const working = ref(false);
const appVersion = ref("...");

const uninstallArmed = ref(false);
const uninstalling = ref(false);
const uninstallReport = ref<UninstallReport | null>(null);
const uninstallError = ref<string | null>(null);
let armTimer: ReturnType<typeof setTimeout> | null = null;

function armUninstall() {
  uninstallArmed.value = true;
  if (armTimer) clearTimeout(armTimer);
  armTimer = setTimeout(() => {
    uninstallArmed.value = false;
  }, 5000);
}

async function confirmUninstall() {
  uninstallArmed.value = false;
  uninstalling.value = true;
  uninstallError.value = null;
  try {
    uninstallReport.value = await tauri.uninstallEverything();
  } catch (e) {
    uninstallError.value = String(e);
  } finally {
    uninstalling.value = false;
  }
}

function cancelUninstall() {
  uninstallArmed.value = false;
  if (armTimer) {
    clearTimeout(armTimer);
    armTimer = null;
  }
}

async function quitApp() {
  await tauri.quitApp();
}

const os = ref("");
const isWindows = computed(() => os.value === "windows");

const launchAtLogin = ref<LaunchAtLogin | null>(null);
const launchAtLoginSaving = ref(false);
const launchAtLoginError = ref<string | null>(null);

async function refreshLaunchAtLogin() {
  try {
    launchAtLogin.value = await tauri.getLaunchAtLogin();
  } catch {
    launchAtLogin.value = null;
  }
}

async function toggleLaunchAtLogin() {
  if (!launchAtLogin.value || launchAtLoginSaving.value) return;
  launchAtLoginError.value = null;
  launchAtLoginSaving.value = true;
  try {
    await tauri.setLaunchAtLogin(!launchAtLogin.value.enabled);
  } catch (e) {
    launchAtLoginError.value = String(e);
  } finally {
    launchAtLoginSaving.value = false;
  }
  await refreshLaunchAtLogin();
}

const exporting = ref(false);
const importing = ref(false);
const lastExport = ref<ExportSummary | null>(null);
const lastImport = ref<ImportReport | null>(null);
const portableError = ref<string | null>(null);
const importMode = ref<ImportMode>("merge");
const exportLiveOnly = ref(false);

function defaultExportName(): string {
  const d = new Date();
  const pad = (n: number) => String(n).padStart(2, "0");
  return `claude-memories-${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}.json`;
}

async function exportMemories() {
  portableError.value = null;
  let path: string | null;
  try {
    path = await save({
      title: "Back up memories",
      defaultPath: defaultExportName(),
      filters: [{ name: "JSON", extensions: ["json"] }],
    });
  } catch (e) {
    portableError.value = `Dialog failed: ${e}`;
    return;
  }
  if (!path) return;

  exporting.value = true;
  try {
    lastExport.value = await tauri.exportMemories(path, exportLiveOnly.value);
  } catch (e) {
    portableError.value = String(e);
  } finally {
    exporting.value = false;
  }
}

async function importMemories() {
  portableError.value = null;
  let picked: string | string[] | null;
  try {
    picked = await open({
      title: "Import memories from JSON",
      multiple: false,
      directory: false,
      filters: [{ name: "JSON", extensions: ["json"] }],
    });
  } catch (e) {
    portableError.value = `Dialog failed: ${e}`;
    return;
  }
  if (!picked) return;
  const path = Array.isArray(picked) ? picked[0] : picked;

  if (importMode.value === "replace") {
    const confirmed = confirm(
      "Replace mode deletes ALL current memories before importing. This cannot be undone. Continue?",
    );
    if (!confirmed) return;
  }

  importing.value = true;
  try {
    lastImport.value = await tauri.importMemories(path, importMode.value);
    await app.loadStatus();
    refreshArchivedCount();
  } catch (e) {
    portableError.value = String(e);
  } finally {
    importing.value = false;
  }
}

getVersion().then((v) => (appVersion.value = v));

type UpdateState =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "up-to-date" }
  | { kind: "available"; version: string; notes: string | null }
  | { kind: "downloading"; version: string; downloaded: number; total: number | null }
  | { kind: "ready"; version: string }
  | { kind: "error"; message: string };

const updateState = ref<UpdateState>({ kind: "idle" });
const pendingUpdate = ref<Update | null>(null);

async function checkForUpdates() {
  updateState.value = { kind: "checking" };
  try {
    const update = await check();
    if (!update) {
      updateState.value = { kind: "up-to-date" };
      return;
    }
    pendingUpdate.value = markRaw(update);
    updateState.value = {
      kind: "available",
      version: update.version,
      notes: update.body ?? null,
    };
  } catch (e) {
    updateState.value = { kind: "error", message: String(e) };
  }
}

async function installUpdate() {
  const update = pendingUpdate.value;
  if (!update) return;
  updateState.value = {
    kind: "downloading",
    version: update.version,
    downloaded: 0,
    total: null,
  };
  try {
    let total: number | null = null;
    let downloaded = 0;
    await update.downloadAndInstall((event) => {
      if (event.event === "Started") {
        total = event.data.contentLength ?? null;
        updateState.value = {
          kind: "downloading",
          version: update.version,
          downloaded: 0,
          total,
        };
      } else if (event.event === "Progress") {
        downloaded += event.data.chunkLength;
        updateState.value = {
          kind: "downloading",
          version: update.version,
          downloaded,
          total,
        };
      } else if (event.event === "Finished") {
        updateState.value = { kind: "ready", version: update.version };
      }
    });
    await relaunch();
  } catch (e) {
    updateState.value = { kind: "error", message: String(e) };
  }
}

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

async function registerMcp() {
  working.value = true;
  try {
    await app.registerMcp();
  } finally {
    working.value = false;
  }
}

async function unregisterMcp() {
  working.value = true;
  try {
    await app.unregisterMcp();
  } finally {
    working.value = false;
  }
}

async function reIngest() {
  working.value = true;
  try {
    await app.runSetup();
  } finally {
    working.value = false;
  }
}

async function toggleAutoOrganize() {
  await app.setAutoOrganizeEnabled(!app.autoOrganize);
}

const splitThresholdInput = ref<number>(app.splitThreshold);
const splitThresholdSaving = ref(false);
const splitThresholdError = ref<string | null>(null);

watch(
  () => app.splitThreshold,
  (v) => {
    splitThresholdInput.value = v;
  },
);

async function saveSplitThreshold() {
  const value = Math.floor(Number(splitThresholdInput.value));
  if (!Number.isFinite(value) || value < 5) {
    splitThresholdError.value = "Threshold must be at least 5.";
    return;
  }
  splitThresholdError.value = null;
  splitThresholdSaving.value = true;
  try {
    await app.setSplitThresholdValue(value);
  } catch (e) {
    splitThresholdError.value = String(e);
  } finally {
    splitThresholdSaving.value = false;
  }
}

const profileSaving = ref<string | null>(null);
const profileError = ref<string | null>(null);

const selectedProfiles = computed(
  () => app.bootstrap?.config_dirs?.filter((d) => d.selected) ?? [],
);

async function toggleProfile(path: string, enabled: boolean) {
  profileError.value = null;
  profileSaving.value = path;
  try {
    await app.setProfileEnabled(path, enabled);
  } catch (e) {
    const message = String(e);
    profileError.value = message.includes("NO_CLAUDE_CLI")
      ? "The claude command was not found, so the MCP server could not be registered for this profile."
      : message;
  } finally {
    profileSaving.value = null;
  }
  await refreshAuthStatus();
}

const organizerDirSaving = ref(false);
const organizerDirError = ref<string | null>(null);

async function onOrganizerDirChange(event: Event) {
  const path = (event.target as HTMLSelectElement).value;
  organizerDirError.value = null;
  organizerDirSaving.value = true;
  try {
    await app.setOrganizerConfigDirPath(path);
  } catch (e) {
    organizerDirError.value = String(e);
  } finally {
    organizerDirSaving.value = false;
  }
  await refreshAuthStatus();
}

const authStatus = ref<AuthStatus | null>(null);
const authChecking = ref(false);
const authWaitingForLogin = ref(false);
let authPollTimer: ReturnType<typeof setInterval> | null = null;

async function refreshAuthStatus() {
  authChecking.value = true;
  try {
    authStatus.value = await tauri.getOrganizerAuthStatus();
  } catch (e) {
    authStatus.value = { logged_in: false, config_dir: "", email: null, org_name: null, auth_method: null, error: String(e) };
  } finally {
    authChecking.value = false;
  }
  if (authStatus.value?.logged_in) stopAuthPolling();
}

function stopAuthPolling() {
  if (authPollTimer) clearInterval(authPollTimer);
  authPollTimer = null;
  authWaitingForLogin.value = false;
}

const LOGIN_POLL_MS = 3000;
const LOGIN_POLL_LIMIT_MS = 5 * 60 * 1000;

async function signInToClaude() {
  organizerDirError.value = null;
  try {
    await tauri.openOrganizerLogin();
  } catch (e) {
    organizerDirError.value = String(e);
    return;
  }
  stopAuthPolling();
  authWaitingForLogin.value = true;
  const startedAt = Date.now();
  authPollTimer = setInterval(() => {
    if (Date.now() - startedAt > LOGIN_POLL_LIMIT_MS) {
      stopAuthPolling();
      return;
    }
    refreshAuthStatus();
  }, LOGIN_POLL_MS);
}

function configDirLabel(path: string): string {
  return app.bootstrap?.config_dirs?.find((d) => d.path === path)?.label ?? path;
}

async function toggleHook() {
  if (app.hookStatus?.enabled) {
    await app.disableHook();
  } else {
    await app.enableHook();
  }
}

async function organizeNow() {
  try {
    await app.runOrganize(true);
  } catch {
    /* error is in store */
  }
}

async function undoLast() {
  try {
    await app.undoLast();
  } catch {
    /* error is in store */
  }
}

// ── Semantic search ────────────────────────────────────────────────────────────

const embeddingStatus = ref<EmbeddingStatus | null>(null);
const embeddingToggeling = ref(false);
let embeddingPollTimer: ReturnType<typeof setInterval> | null = null;

async function refreshEmbeddingStatus() {
  try {
    embeddingStatus.value = await tauri.getEmbeddingStatus();
  } catch {
    /* silently ignore — feature may not be available */
  }
}

async function toggleSemanticSearch() {
  if (embeddingToggeling.value) return;
  embeddingToggeling.value = true;
  try {
    if (embeddingStatus.value?.enabled) {
      await tauri.disableSemanticSearch();
    } else {
      await tauri.enableSemanticSearch();
    }
    await refreshEmbeddingStatus();
    startEmbeddingPolling();
  } catch (e) {
    app.error = String(e);
  } finally {
    embeddingToggeling.value = false;
  }
}

function startEmbeddingPolling() {
  if (embeddingPollTimer) return;
  embeddingPollTimer = setInterval(async () => {
    await refreshEmbeddingStatus();
    const s = embeddingStatus.value;
    if (s && !s.is_downloading && !s.is_sweeping) {
      clearInterval(embeddingPollTimer!);
      embeddingPollTimer = null;
    }
  }, 2000);
}

const archivedCount = ref<number | null>(null);

function refreshArchivedCount() {
  tauri
    .listArchivedMemories("", null, 1, 0)
    .then((page) => (archivedCount.value = page.total))
    .catch(() => (archivedCount.value = null));
}

onMounted(async () => {
  app.loadStatus();
  refreshArchivedCount();
  tauri.getOs().then((v) => (os.value = v));
  refreshLaunchAtLogin();
  refreshAuthStatus();
  await refreshEmbeddingStatus();
  if (embeddingStatus.value?.is_downloading || embeddingStatus.value?.is_sweeping) {
    startEmbeddingPolling();
  }
});

onUnmounted(() => {
  if (embeddingPollTimer) {
    clearInterval(embeddingPollTimer);
    embeddingPollTimer = null;
  }
  stopAuthPolling();
});

function embeddingStatusLabel(s: EmbeddingStatus): string {
  if (s.is_downloading) return "Downloading model (~275 MB)…";
  if (!s.model_ready && s.enabled) return "Initializing model…";
  if (s.is_sweeping) return `Indexing ${s.indexed_count} / ${s.total_count} memories…`;
  if (s.model_ready && s.indexed_count < s.total_count)
    return `${s.indexed_count} / ${s.total_count} indexed — sweep complete`;
  if (s.model_ready) return `Ready · ${s.total_count} memories indexed`;
  return "Disabled";
}

function embeddingStatusClass(s: EmbeddingStatus): string {
  if (!s.enabled) return "";
  if (s.is_downloading || s.is_sweeping) return "live";
  if (s.model_ready) return "ok";
  return "";
}

function goHome() {
  router.push({ name: "home" });
}
</script>

<template>
  <div class="settings">
    <!-- Header -->
    <div class="page-head">
      <button class="back-link" @click="goHome">
        <span class="back-arrow" aria-hidden="true">←</span>
        Home
      </button>
      <h1 class="page-title">Settings</h1>
    </div>

    <!-- General -->
    <section class="section">
      <h2 class="section-title">General</h2>

      <div v-if="launchAtLogin?.supported" class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Start when I sign in</div>
            <p class="sub">
              Starts in the notification area, without opening this window.
              Claude Code gets its memories either way; this keeps the
              dashboard one click away.
            </p>
            <div v-if="launchAtLoginError" class="error inline-error">
              {{ launchAtLoginError }}
            </div>
          </div>
          <button
            class="toggle"
            :class="{ 'is-on': launchAtLogin.enabled }"
            :aria-pressed="launchAtLogin.enabled"
            :disabled="launchAtLoginSaving"
            aria-label="Start when I sign in"
            @click="toggleLaunchAtLogin"
          >
            <span class="toggle-knob"></span>
          </button>
        </div>
      </div>
      <div v-else class="card">
        <div class="label">Launch at login</div>
        <p class="sub">
          To start automatically on login, open
          <kbd class="kbd">System Settings</kbd>
          <span class="chev">›</span>
          <kbd class="kbd">General</kbd>
          <span class="chev">›</span>
          <kbd class="kbd">Login Items</kbd>
          and add Claude Memory Manager.
        </p>
      </div>
    </section>

    <!-- Updates -->
    <section class="section">
      <h2 class="section-title">Updates</h2>

      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">App version</div>
            <div class="sub">
              <span v-if="updateState.kind === 'idle'" class="status-line">
                Current version v{{ appVersion }}
              </span>
              <span v-else-if="updateState.kind === 'checking'" class="status-line">
                <span class="status-dot"></span>
                Checking for updates…
              </span>
              <span v-else-if="updateState.kind === 'up-to-date'" class="status-line ok">
                <span class="status-dot"></span>
                You're on the latest version (v{{ appVersion }})
              </span>
              <span v-else-if="updateState.kind === 'available'" class="status-line warn">
                <span class="status-dot"></span>
                Update available: v{{ updateState.version }}
              </span>
              <span v-else-if="updateState.kind === 'downloading'" class="status-line">
                <span class="status-dot"></span>
                Downloading v{{ updateState.version }} —
                {{ formatBytes(updateState.downloaded) }}{{ updateState.total
                  ? ` / ${formatBytes(updateState.total)}`
                  : "" }}
              </span>
              <span v-else-if="updateState.kind === 'ready'" class="status-line ok">
                <span class="status-dot"></span>
                v{{ updateState.version }} installed — relaunching…
              </span>
              <span v-else-if="updateState.kind === 'error'" class="status-line warn">
                <span class="status-dot"></span>
                {{ updateState.message }}
              </span>
            </div>
          </div>
          <div class="button-group">
            <button
              v-if="updateState.kind !== 'available' && updateState.kind !== 'downloading' && updateState.kind !== 'ready'"
              class="primary-btn sm"
              :disabled="updateState.kind === 'checking'"
              @click="checkForUpdates"
            >
              {{ updateState.kind === "checking" ? "Checking…" : "Check for updates" }}
            </button>
            <button
              v-if="updateState.kind === 'available'"
              class="primary-btn sm"
              @click="installUpdate"
            >
              Install v{{ updateState.version }}
            </button>
          </div>
        </div>

        <p
          v-if="updateState.kind === 'available' && updateState.notes"
          class="sub release-notes"
        >
          {{ updateState.notes }}
        </p>
      </div>
    </section>

    <!-- Claude Code integration -->
    <section class="section">
      <h2 class="section-title">Claude Code integration</h2>

      <!-- Claude profiles -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Claude profiles</div>
            <p class="sub">
              Which Claude Code profiles use this app. Switching a profile on
              installs the memory hook, MCP server and CLAUDE.md section
              there; switching it off removes them. Your memories are shared
              and stay where they are.
            </p>
            <div v-if="profileError" class="error inline-error">
              {{ profileError }}
            </div>
          </div>
        </div>
        <div v-if="app.bootstrap?.config_dirs?.length" class="ledger">
          <div
            v-for="config in app.bootstrap.config_dirs"
            :key="config.path"
            class="ledger-row profile-row"
          >
            <span class="ledger-dot" :class="{ 'is-ok': config.selected }"></span>
            <span class="ledger-label">{{ config.label }}</span>
            <code class="ledger-path">{{ config.path }}</code>
            <button
              class="toggle"
              :class="{ 'is-on': config.selected }"
              :aria-pressed="config.selected"
              :aria-label="`Use this app with the ${config.label} profile`"
              :title="
                config.selected && selectedProfiles.length === 1
                  ? 'At least one profile has to stay in use'
                  : ''
              "
              :disabled="
                profileSaving !== null ||
                (config.selected && selectedProfiles.length === 1)
              "
              @click="toggleProfile(config.path, !config.selected)"
            >
              <span class="toggle-knob"></span>
            </button>
          </div>
        </div>
      </div>

      <!-- MCP Server -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">MCP server</div>
            <div class="sub">
              <span v-if="app.mcpStatus?.registered" class="status-line ok">
                <span class="status-dot"></span>
                Registered in every profile in use
              </span>
              <span v-else class="status-line warn">
                <span class="status-dot"></span>
                Not registered in every profile in use
              </span>
            </div>
          </div>
          <div class="button-group">
            <button
              class="primary-btn sm"
              :disabled="working"
              @click="registerMcp"
            >
              {{ working ? "Working…" : "Register" }}
            </button>
            <button
              v-if="app.mcpStatus?.registered"
              class="ghost-btn sm"
              :disabled="working"
              @click="unregisterMcp"
            >
              Unregister
            </button>
          </div>
        </div>

        <div v-if="app.mcpStatus?.per_config?.length" class="ledger">
          <div
            v-for="config in app.mcpStatus.per_config"
            :key="config.path"
            class="ledger-row"
          >
            <span class="ledger-dot" :class="{ 'is-ok': config.registered }"></span>
            <span class="ledger-label">{{ config.label }}</span>
            <code class="ledger-path">{{ config.path }}</code>
            <span class="ledger-status" :class="config.registered ? 'is-ok' : 'is-warn'">
              {{ config.registered ? "registered" : "missing" }}
            </span>
          </div>
        </div>
      </div>

      <!-- Hook -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Auto memory injection</div>
            <p class="sub">
              <span v-if="app.hookStatus?.enabled">
                Claude receives relevant memories on every message. No tool call required.
              </span>
              <span v-else>
                Claude only sees memories when it explicitly calls
                <code class="inline-code">memory_search</code>.
              </span>
            </p>
          </div>
          <button
            class="toggle"
            :class="{ 'is-on': app.hookStatus?.enabled }"
            :aria-pressed="!!app.hookStatus?.enabled"
            aria-label="Toggle auto memory injection"
            @click="toggleHook"
          >
            <span class="toggle-knob"></span>
          </button>
        </div>
        <div v-if="app.hookStatus?.per_config?.length" class="ledger">
          <div
            v-for="config in app.hookStatus.per_config"
            :key="config.path"
            class="ledger-row"
          >
            <span class="ledger-dot" :class="{ 'is-ok': config.installed }"></span>
            <span class="ledger-label">{{ config.label }}</span>
            <code class="ledger-path">{{ config.path }}/settings.json</code>
            <span class="ledger-status" :class="config.installed ? 'is-ok' : 'is-warn'">
              {{ config.installed ? "installed" : "missing" }}
            </span>
          </div>
        </div>
      </div>

      <!-- Organizer account -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Organizer account</div>
            <p class="sub">
              Profile the organizer and dreamer sign in as when they run
              <code class="inline-code">claude -p</code>. Every AI pass bills
              this account, whichever profile saved the memory.
            </p>
            <div class="sub">
              <span v-if="authChecking && !authStatus" class="status-line">
                <span class="status-dot"></span>
                Checking sign-in…
              </span>
              <span v-else-if="authStatus?.logged_in" class="status-line ok">
                <span class="status-dot"></span>
                Signed in{{ authStatus.email ? ` as ${authStatus.email}` : "" }}{{ authStatus.org_name ? ` (${authStatus.org_name})` : "" }}
              </span>
              <span v-else-if="authWaitingForLogin" class="status-line">
                <span class="status-dot pulse"></span>
                Finish signing in in the Terminal window that opened…
              </span>
              <span v-else-if="authStatus?.error" class="status-line warn">
                <span class="status-dot"></span>
                {{ authStatus.error }}
              </span>
              <span v-else-if="authStatus" class="status-line warn">
                <span class="status-dot"></span>
                Not signed in — organize and dream can't run until you sign in
              </span>
            </div>
            <div v-if="organizerDirError" class="error inline-error">
              {{ organizerDirError }}
            </div>
          </div>
          <select
            class="dir-select"
            :value="app.organizerConfigDir?.configured ?? ''"
            :disabled="organizerDirSaving"
            aria-label="Organizer account"
            @change="onOrganizerDirChange"
          >
            <option value="">
              Auto{{ app.organizerConfigDir?.effective ? ` (${configDirLabel(app.organizerConfigDir.effective)})` : "" }}
            </option>
            <option
              v-for="config in app.bootstrap?.config_dirs ?? []"
              :key="config.path"
              :value="config.path"
            >
              {{ config.label }}
            </option>
          </select>
        </div>
        <div class="button-group auth-actions">
          <button
            v-if="authStatus && !authStatus.logged_in"
            class="primary-btn sm"
            :disabled="authWaitingForLogin"
            @click="signInToClaude"
          >
            Sign in
          </button>
          <button
            class="ghost-btn sm"
            :disabled="authChecking"
            @click="refreshAuthStatus"
          >
            {{ authChecking ? "Checking…" : "Check sign-in" }}
          </button>
        </div>
      </div>

      <!-- CLAUDE.md bootstrap -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">CLAUDE.md bootstrap</div>
            <div class="sub">
              <span
                v-if="selectedProfiles.length && selectedProfiles.every((d) => d.managed_section_present)"
                class="status-line ok"
              >
                <span class="status-dot"></span>
                Installed in every profile in use
              </span>
              <span
                v-else-if="app.bootstrap?.managed_section_present"
                class="status-line warn"
              >
                <span class="status-dot"></span>
                Partially installed
              </span>
              <span v-else class="status-line warn">
                <span class="status-dot"></span>
                Not installed
              </span>
            </div>
          </div>
        </div>
        <div v-if="selectedProfiles.length" class="ledger">
          <div
            v-for="config in selectedProfiles"
            :key="config.path"
            class="ledger-row"
          >
            <span class="ledger-dot" :class="{ 'is-ok': config.managed_section_present }"></span>
            <span class="ledger-label">{{ config.label }}</span>
            <code class="ledger-path">{{ config.path }}/CLAUDE.md</code>
            <span class="ledger-status" :class="config.managed_section_present ? 'is-ok' : 'is-warn'">
              {{ config.managed_section_present ? "managed" : "missing" }}
            </span>
          </div>
        </div>
      </div>
    </section>

    <!-- Memory store -->
    <section class="section">
      <h2 class="section-title">Memory store</h2>

      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">
              <span class="count">{{ app.totalMemories }}</span>
              <span class="count-label">
                memor<template v-if="app.totalMemories === 1">y</template><template v-else>ies</template>
                stored
              </span>
            </div>
            <div class="sub">
              Imported from <code class="inline-code">~/.claude*/projects/**/memory</code>.
            </div>
          </div>
          <button
            class="ghost-btn sm"
            :disabled="working"
            @click="reIngest"
          >
            {{ working ? "Re-ingesting…" : "Re-ingest" }}
          </button>
        </div>
      </div>

      <div v-if="app.lastSetupReport" class="card muted">
        <div class="label">Last ingestion</div>
        <div class="report">
          <span>
            <span class="num">{{ app.lastSetupReport.ingestion.files_scanned }}</span>
            scanned
          </span>
          <span class="sep">·</span>
          <span>
            <span class="num">{{ app.lastSetupReport.ingestion.memories_imported }}</span>
            imported
          </span>
          <span class="sep">·</span>
          <span>
            <span class="num">{{ app.lastSetupReport.ingestion.memories_skipped }}</span>
            deduped
          </span>
        </div>
        <div v-if="app.lastSetupReport.ingestion.errors.length" class="errors">
          <details>
            <summary>
              {{ app.lastSetupReport.ingestion.errors.length }} error{{ app.lastSetupReport.ingestion.errors.length === 1 ? "" : "s" }}
            </summary>
            <ul>
              <li v-for="(err, i) in app.lastSetupReport.ingestion.errors" :key="i">{{ err }}</li>
            </ul>
          </details>
        </div>
      </div>

      <!-- Changing workplace -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Changing workplace</div>
            <p class="sub">
              Left a company or a team? Archive the memories that only applied
              there in one pass, and keep the ones about you.
            </p>
          </div>
          <button class="ghost-btn sm" @click="router.push({ name: 'workplace' })">
            Open…
          </button>
        </div>
      </div>

      <!-- Archived memories -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">
              Archived memories
              <span v-if="archivedCount !== null" class="count-note">{{ archivedCount }}</span>
            </div>
            <p class="sub">
              Kept in the store but never shown to Claude. Search them and
              restore any you want back.
            </p>
          </div>
          <button class="ghost-btn sm" @click="router.push({ name: 'archive' })">
            Browse…
          </button>
        </div>
      </div>

      <!-- Export -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Back up memories</div>
            <p class="sub">
              Save a JSON bundle of topics, memories, and edges. Useful before
              a reinstall or when moving machines. <strong>Everything</strong>
              keeps archived memories archived; <strong>Live only</strong>
              leaves them out, for a machine that should never hold them.
            </p>
          </div>
          <div class="button-group">
            <div class="seg" role="radiogroup" aria-label="What to export">
              <button
                type="button"
                class="seg-option"
                :class="{ 'is-active': !exportLiveOnly }"
                :disabled="exporting"
                role="radio"
                :aria-checked="!exportLiveOnly"
                @click="exportLiveOnly = false"
              >
                Everything
              </button>
              <button
                type="button"
                class="seg-option"
                :class="{ 'is-active': exportLiveOnly }"
                :disabled="exporting"
                role="radio"
                :aria-checked="exportLiveOnly"
                @click="exportLiveOnly = true"
              >
                Live only
              </button>
            </div>
            <button
              class="ghost-btn sm"
              :disabled="exporting"
              @click="exportMemories"
            >
              {{ exporting ? "Exporting…" : "Export JSON…" }}
            </button>
          </div>
        </div>
        <div v-if="lastExport" class="trace">
          <span class="trace-check">✓</span>
          Exported
          <span class="num">{{ lastExport.memory_count }}</span>
          memor{{ lastExport.memory_count === 1 ? "y" : "ies" }}
          ({{ Math.round(lastExport.bytes_written / 1024) }} KB) to
          <code class="inline-code">{{ lastExport.path }}</code>
        </div>
      </div>

      <!-- Import -->
      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Import memories</div>
            <p class="sub">
              Restore a JSON bundle. <strong>Merge</strong> skips duplicates;
              <strong>Replace</strong> wipes everything first.
            </p>
          </div>
          <div class="button-group">
            <div class="seg" role="radiogroup" aria-label="Import mode">
              <button
                type="button"
                class="seg-option"
                :class="{ 'is-active': importMode === 'merge' }"
                :disabled="importing"
                role="radio"
                :aria-checked="importMode === 'merge'"
                @click="importMode = 'merge'"
              >
                Merge
              </button>
              <button
                type="button"
                class="seg-option"
                :class="{ 'is-active': importMode === 'replace' }"
                :disabled="importing"
                role="radio"
                :aria-checked="importMode === 'replace'"
                @click="importMode = 'replace'"
              >
                Replace
              </button>
            </div>
            <button
              class="ghost-btn sm"
              :disabled="importing"
              @click="importMemories"
            >
              {{ importing ? "Importing…" : "Import JSON…" }}
            </button>
          </div>
        </div>
        <div v-if="lastImport" class="trace">
          <span class="trace-check">✓</span>
          Added <span class="num">{{ lastImport.memories_added }}</span>,
          skipped <span class="num">{{ lastImport.memories_skipped }}</span> dup<template v-if="lastImport.memories_skipped !== 1">s</template>,
          topics <span class="num">+{{ lastImport.topics_added }}</span>,
          edges <span class="num">+{{ lastImport.edges_added }}</span><span v-if="lastImport.edges_skipped"> ({{ lastImport.edges_skipped }} skipped)</span>
        </div>
        <div v-if="lastImport?.errors?.length" class="errors">
          <details>
            <summary>
              {{ lastImport.errors.length }} error{{ lastImport.errors.length === 1 ? "" : "s" }}
            </summary>
            <ul>
              <li v-for="(err, i) in lastImport.errors" :key="i">{{ err }}</li>
            </ul>
          </details>
        </div>
      </div>

      <div v-if="portableError" class="error inline-error">
        {{ portableError }}
      </div>
    </section>

    <!-- Organization -->
    <section class="section">
      <h2 class="section-title">Organization</h2>

      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Auto-organize</div>
            <p class="sub">
              Classify memories into topics and merge duplicates automatically
              when the app opens.
            </p>
          </div>
          <button
            class="toggle"
            :class="{ 'is-on': app.autoOrganize }"
            :aria-pressed="app.autoOrganize"
            aria-label="Toggle auto-organize"
            @click="toggleAutoOrganize"
          >
            <span class="toggle-knob"></span>
          </button>
        </div>
      </div>

      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Split threshold</div>
            <p class="sub">
              When a topic grows to this many memories, the organizer may
              propose splitting it into narrower sub-topics. Minimum 5. Default
              is 15.
            </p>
            <div v-if="splitThresholdError" class="error inline-error">
              {{ splitThresholdError }}
            </div>
          </div>
          <div class="button-group">
            <input
              v-model.number="splitThresholdInput"
              type="number"
              min="5"
              class="threshold-input"
              :disabled="splitThresholdSaving"
              @keyup.enter="saveSplitThreshold"
            />
            <button
              class="primary-btn sm"
              :disabled="
                splitThresholdSaving ||
                splitThresholdInput === app.splitThreshold
              "
              @click="saveSplitThreshold"
            >
              {{ splitThresholdSaving ? "Saving…" : "Save" }}
            </button>
          </div>
        </div>
      </div>

      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Organize now</div>
            <div class="sub">
              <span v-if="app.organizing" class="status-line live">
                <span class="status-dot pulse"></span>
                Running
              </span>
              <span v-else-if="app.lastOrganizeReport">
                Last run classified
                <span class="num">{{ app.lastOrganizeReport.classified_count }}</span>,
                merged <span class="num">{{ app.lastOrganizeReport.merged_count }}</span><template v-if="app.lastOrganizeReport.new_topics_created.length">,
                {{ app.lastOrganizeReport.new_topics_created.length }} new topic<template v-if="app.lastOrganizeReport.new_topics_created.length !== 1">s</template></template><template v-if="app.lastOrganizeReport.split_topics?.length">,
                split <span class="num">{{ app.lastOrganizeReport.split_topics.length }}</span> topic<template v-if="app.lastOrganizeReport.split_topics.length !== 1">s</template></template><template v-if="app.lastOrganizeReport.conflicts_auto_resolved">,
                settled <span class="num">{{ app.lastOrganizeReport.conflicts_auto_resolved }}</span> contradiction<template v-if="app.lastOrganizeReport.conflicts_auto_resolved !== 1">s</template> (newer kept)</template><template v-if="app.lastOrganizeReport.conflicts_waiting">,
                <span class="num">{{ app.lastOrganizeReport.conflicts_waiting }}</span> to decide in Dreaming</template><template v-if="app.lastOrganizeReport.snapshots_archived">,
                archived <span class="num">{{ app.lastOrganizeReport.snapshots_archived }}</span> stale status snapshot<template v-if="app.lastOrganizeReport.snapshots_archived !== 1">s</template></template><template v-if="app.lastOrganizeReport.abstractions_proposed">,
                <span class="num">{{ app.lastOrganizeReport.abstractions_proposed }}</span> general lesson<template v-if="app.lastOrganizeReport.abstractions_proposed !== 1">s</template> to review in Dreaming</template>.
                <template v-if="app.lastOrganizeReport.errors?.length">
                  <span class="organize-errors">
                    {{ app.lastOrganizeReport.errors.length }} error{{ app.lastOrganizeReport.errors.length === 1 ? '' : 's' }}:
                    {{ app.lastOrganizeReport.errors.join(' | ') }}
                  </span>
                </template>
              </span>
              <span v-else>Run a classification and dedup pass right now.</span>
            </div>
          </div>
          <div class="button-group">
            <button
              class="ghost-btn sm"
              :disabled="app.organizing"
              @click="undoLast"
            >
              Undo last
            </button>
            <button
              class="primary-btn sm"
              :disabled="app.organizing"
              @click="organizeNow"
            >
              {{ app.organizing ? "Running…" : "Organize" }}
            </button>
          </div>
        </div>
      </div>
    </section>

    <!-- Semantic search -->
    <section class="section">
      <h2 class="section-title">Semantic search</h2>

      <div class="card">
        <div class="row">
          <div class="row-main">
            <div class="label">Local embedding model</div>
            <p class="sub">
              Enable to download <strong>nomic-embed-text-v1.5</strong> (~275 MB) and index
              all memories locally. Searches become semantic rather than keyword-only.
              The hook and MCP server continue using fast keyword search — semantic
              results are GUI-only.
            </p>
            <div v-if="embeddingStatus" class="sub" style="margin-top: 0.375rem;">
              <span
                class="status-line"
                :class="embeddingStatusClass(embeddingStatus)"
              >
                <span
                  class="status-dot"
                  :class="{ pulse: embeddingStatus.is_downloading || embeddingStatus.is_sweeping }"
                ></span>
                {{ embeddingStatusLabel(embeddingStatus) }}
              </span>
            </div>
          </div>
          <button
            class="toggle"
            :class="{ 'is-on': embeddingStatus?.enabled }"
            :aria-pressed="!!embeddingStatus?.enabled"
            :disabled="embeddingToggeling"
            aria-label="Toggle semantic search"
            @click="toggleSemanticSearch"
          >
            <span class="toggle-knob"></span>
          </button>
        </div>
      </div>

      <div v-if="embeddingStatus?.enabled && !embeddingStatus.model_ready && !embeddingStatus.is_downloading" class="card muted">
        <p class="sub">
          Model download may still be in progress in the background. The status above
          will update automatically when indexing begins.
        </p>
      </div>
    </section>

    <!-- Danger zone -->
    <section class="section">
      <h2 class="section-title danger-section-title">Danger zone</h2>

      <div class="card danger-card" :class="{ 'is-armed': uninstallArmed }">
        <div v-if="!uninstallReport" class="row">
          <div class="row-main">
            <div class="label">Uninstall cleanly</div>
            <p v-if="isWindows" class="sub">
              Takes the app out of Claude Code (CLAUDE.md section,
              settings.json hook, MCP registration), stops it starting when
              you sign in, and deletes
              <code class="inline-code">~/.claude-memory-manager/</code>.
              Open Claude Code sessions lose their memory tools. Removing the
              app in Windows Settings on its own also takes it out of Claude
              Code, but keeps your memories; click this first to remove them
              too.
              <strong class="danger-strong">All memories will be deleted.</strong>
            </p>
            <p v-else class="sub">
              Dragging the app to the Trash runs none of our cleanup code, so
              bootstrap artifacts (CLAUDE.md section, settings.json hook, MCP
              registration, <code class="inline-code">~/.claude-memory-manager/</code>)
              would be left behind. Click this before removing the app.
              <strong class="danger-strong">All memories will be deleted.</strong>
            </p>
          </div>
          <div class="button-group">
            <template v-if="!uninstallArmed">
              <button
                class="danger-btn"
                :disabled="uninstalling"
                @click="armUninstall"
              >
                Uninstall…
              </button>
            </template>
            <template v-else>
              <button
                class="ghost-btn sm"
                :disabled="uninstalling"
                @click="cancelUninstall"
              >
                Cancel
              </button>
              <button
                class="danger-confirm-btn"
                :disabled="uninstalling"
                @click="confirmUninstall"
              >
                {{ uninstalling ? "Uninstalling…" : "Yes, delete everything" }}
              </button>
            </template>
          </div>
        </div>

        <div v-else class="uninstall-result">
          <div class="label">
            <span
              v-if="uninstallReport.data_dir_removed && uninstallReport.steps.every((s) => s.success)"
              class="status-line ok"
            >
              <span class="status-dot"></span>
              Uninstalled cleanly
            </span>
            <span v-else class="status-line warn">
              <span class="status-dot"></span>
              Completed with warnings
            </span>
          </div>
          <p class="sub">
            <template v-if="isWindows">
              Quit this app, then remove it in Windows Settings → Apps →
              Installed apps.
            </template>
            <template v-else>
              You can now quit this app and drag
              <code class="inline-code">Claude Memory Manager.app</code> to the
              Trash.
            </template>
            {{ uninstallReport.data_dir_removed
              ? "Your memories have been deleted."
              : `Your memories are still at ${uninstallReport.data_dir_path}.` }}
          </p>
          <button class="ghost-btn sm quit-btn" @click="quitApp">Quit now</button>
          <ul class="uninstall-steps">
            <li
              v-for="(step, i) in uninstallReport.steps"
              :key="i"
              :class="{ ok: step.success, warn: !step.success }"
            >
              <span class="step-glyph">{{ step.success ? "✓" : "✗" }}</span>
              <span>{{ step.label }}</span>
              <span v-if="step.error" class="step-error">— {{ step.error }}</span>
            </li>
          </ul>
        </div>

        <div v-if="uninstallError" class="error inline-error">
          {{ uninstallError }}
        </div>
      </div>
    </section>

    <!-- Footer -->
    <footer class="footer">
      Claude Memory Manager · v{{ appVersion }}
    </footer>

    <div v-if="app.error" class="error">{{ app.error }}</div>
  </div>
</template>

<style scoped>
.settings {
  max-width: 42rem;
  margin: 0 auto;
  padding: 1.5rem 1.5rem 3rem;
}

.quit-btn {
  align-self: flex-start;
  margin: 0.25rem 0 0.75rem;
}

/* Header */
.page-head {
  margin-bottom: 2rem;
}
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
  transition: color 0.15s ease, background 0.15s ease;
}
.back-link:hover {
  color: var(--color-text-primary);
  background: var(--color-surface-hover);
}
.back-arrow {
  display: inline-block;
  transition: transform 0.2s ease;
}
.back-link:hover .back-arrow {
  transform: translateX(-2px);
}
.page-title {
  margin: 0.75rem 0 0;
  font-size: 1.5rem;
  font-weight: 600;
  color: var(--color-text-primary);
  letter-spacing: -0.02em;
}

/* Section */
.section {
  margin-bottom: 2rem;
}
.section-title {
  margin: 0 0 0.625rem;
  font-size: 0.6875rem;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.08em;
  color: var(--color-text-muted);
}
.danger-section-title {
  color: var(--color-health-error);
}

/* Card */
.card {
  border: 1px solid var(--color-border);
  background: var(--color-surface-alt);
  border-radius: 0.5rem;
  padding: 0.875rem 1rem;
  margin-bottom: 0.375rem;
}
.card.muted {
  background: transparent;
  border-style: dashed;
}

.row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 1rem;
}
.row-main {
  min-width: 0;
  flex: 1;
}

/* Typography */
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

.release-notes {
  margin-top: 0.75rem;
  padding: 0.5rem 0.75rem;
  background: var(--color-surface);
  border-radius: 0.25rem;
  white-space: pre-wrap;
}

.inline-code {
  font-family: ui-monospace, "SF Mono", Menlo, monospace;
  font-size: 0.6875rem;
  padding: 0.0625rem 0.25rem;
  background: var(--color-surface);
  border: 1px solid var(--color-border);
  border-radius: 0.1875rem;
  color: var(--color-accent);
}
.kbd {
  display: inline-block;
  padding: 0.0625rem 0.3125rem;
  border: 1px solid var(--color-border-light);
  border-radius: 0.1875rem;
  background: var(--color-surface);
  font-family: inherit;
  font-size: 0.6875rem;
  color: var(--color-text-primary);
  line-height: 1.4;
}
.chev {
  color: var(--color-text-muted);
  padding: 0 0.125rem;
}

/* Memory-count inline lockup */
.count {
  font-size: 1.125rem;
  font-weight: 600;
  color: var(--color-accent);
  font-variant-numeric: tabular-nums;
  margin-right: 0.375rem;
}
.count-label {
  font-weight: 500;
  color: var(--color-text-primary);
}
.count-note {
  margin-left: 0.375rem;
  font-size: 0.6875rem;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  color: var(--color-text-secondary);
}

/* Inline status line */
.status-line {
  display: inline-flex;
  align-items: center;
  gap: 0.4375rem;
  font-size: 0.75rem;
}
.status-line.ok { color: var(--color-health-ok); }
.status-line.warn { color: var(--color-health-warning); }
.status-line.live { color: var(--color-accent); }
.organize-errors { color: var(--color-health-error); display: block; margin-top: 0.25rem; font-size: 0.8em; }
.status-dot {
  width: 0.375rem;
  height: 0.375rem;
  border-radius: 50%;
  background: currentColor;
  flex-shrink: 0;
  opacity: 0.9;
}
.status-dot.pulse {
  animation: pulse 1.4s ease-in-out infinite;
}
@keyframes pulse {
  0%, 100% { opacity: 0.5; }
  50% { opacity: 1; }
}

/* Ledger (per-config) */
.ledger {
  margin-top: 0.75rem;
  padding-top: 0.625rem;
  border-top: 1px solid var(--color-border);
  display: flex;
  flex-direction: column;
}
.ledger-row {
  display: grid;
  grid-template-columns: 0.75rem minmax(4rem, auto) 1fr auto;
  align-items: center;
  gap: 0.625rem;
  padding: 0.3125rem 0;
  font-size: 0.6875rem;
}
.ledger-row + .ledger-row {
  border-top: 1px solid color-mix(in srgb, var(--color-border) 50%, transparent);
}
.ledger-dot {
  width: 0.375rem;
  height: 0.375rem;
  border-radius: 50%;
  background: var(--color-health-warning);
  justify-self: center;
}
.ledger-dot.is-ok {
  background: var(--color-health-ok);
}
.ledger-label {
  color: var(--color-text-primary);
  font-weight: 500;
  text-transform: capitalize;
}
.ledger-path {
  font-family: ui-monospace, "SF Mono", Menlo, monospace;
  color: var(--color-text-muted);
  font-size: 0.625rem;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.ledger-status {
  text-transform: uppercase;
  font-size: 0.5625rem;
  letter-spacing: 0.08em;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}
.profile-row { padding: 0.4375rem 0; }
.profile-row .toggle:disabled { opacity: 0.5; cursor: not-allowed; }
.ledger-status.is-ok { color: var(--color-health-ok); }
.ledger-status.is-warn { color: var(--color-health-warning); }

/* Report line */
.report {
  margin-top: 0.375rem;
  font-size: 0.75rem;
  color: var(--color-text-secondary);
  display: flex;
  gap: 0.5rem;
  flex-wrap: wrap;
  align-items: baseline;
}
.num {
  color: var(--color-text-primary);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}
.sep {
  color: var(--color-border-light);
}

/* Trace (post-action result line) */
.trace {
  margin-top: 0.625rem;
  padding-top: 0.625rem;
  border-top: 1px solid var(--color-border);
  font-size: 0.6875rem;
  color: var(--color-text-secondary);
  line-height: 1.55;
  word-break: break-word;
}
.trace-check {
  color: var(--color-health-ok);
  margin-right: 0.3125rem;
  font-weight: 600;
}

/* Buttons */
.button-group {
  display: flex;
  gap: 0.5rem;
  flex-shrink: 0;
  align-items: center;
}
.auth-actions {
  margin-top: 0.625rem;
}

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
  transition: background 0.15s ease;
}
.primary-btn:hover:not(:disabled) {
  background: var(--color-accent-hover);
}
.primary-btn:disabled { opacity: 0.5; cursor: not-allowed; }

.threshold-input {
  width: 4.5rem;
  padding: 0.375rem 0.5rem;
  font-size: 0.75rem;
  font-family: inherit;
  background: var(--color-bg);
  color: var(--color-text);
  border: 1px solid var(--color-border);
  border-radius: 0.3125rem;
  text-align: right;
}
.threshold-input:focus {
  outline: none;
  border-color: var(--color-accent);
}
.threshold-input:disabled { opacity: 0.5; cursor: not-allowed; }

.dir-select {
  padding: 0.375rem 0.5rem;
  font-size: 0.75rem;
  font-family: inherit;
  background: var(--color-bg);
  color: var(--color-text);
  border: 1px solid var(--color-border);
  border-radius: 0.3125rem;
}
.dir-select:focus {
  outline: none;
  border-color: var(--color-accent);
}
.dir-select:disabled { opacity: 0.5; cursor: not-allowed; }

.ghost-btn {
  padding: 0.375rem 0.875rem;
  font-size: 0.6875rem;
  background: transparent;
  color: var(--color-text-secondary);
  border: 1px solid var(--color-border);
  border-radius: 0.3125rem;
  cursor: pointer;
  font-family: inherit;
  transition: border-color 0.15s ease, color 0.15s ease;
}
.ghost-btn:hover:not(:disabled) {
  color: var(--color-text-primary);
  border-color: var(--color-border-light);
}
.ghost-btn:disabled { opacity: 0.5; cursor: not-allowed; }

/* Segmented Merge/Replace */
.seg {
  display: inline-flex;
  padding: 0.1875rem;
  background: var(--color-surface);
  border: 1px solid var(--color-border);
  border-radius: 0.3125rem;
}
.seg-option {
  padding: 0.1875rem 0.5625rem;
  font-size: 0.6875rem;
  font-family: inherit;
  color: var(--color-text-muted);
  background: transparent;
  border: none;
  border-radius: 0.1875rem;
  cursor: pointer;
  transition: background 0.15s ease, color 0.15s ease;
}
.seg-option:hover:not(:disabled):not(.is-active) {
  color: var(--color-text-secondary);
}
.seg-option.is-active {
  background: var(--color-surface-active);
  color: var(--color-text-primary);
  font-weight: 600;
}
.seg-option:disabled { opacity: 0.5; cursor: not-allowed; }

/* Toggle */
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
  transition: background 0.15s ease, border-color 0.15s ease;
}
.toggle.is-on {
  background: var(--color-accent);
  border-color: var(--color-accent);
}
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
.toggle.is-on .toggle-knob {
  transform: translateX(1rem);
  background: #1a1410;
}

/* Errors */
.errors {
  margin-top: 0.625rem;
  font-size: 0.6875rem;
  color: var(--color-health-error);
}
.errors summary { cursor: pointer; }
.errors ul { margin: 0.375rem 0 0; padding-left: 1rem; }

.error {
  margin-top: 0.75rem;
  padding: 0.625rem 0.875rem;
  border: 1px solid color-mix(in srgb, var(--color-health-error) 30%, transparent);
  background: color-mix(in srgb, var(--color-health-error) 8%, transparent);
  color: var(--color-health-error);
  border-radius: 0.3125rem;
  font-size: 0.75rem;
}
.inline-error { margin-top: 0.625rem; }

/* Danger zone */
.danger-card {
  border-color: color-mix(in srgb, var(--color-health-error) 30%, var(--color-border));
  transition: border-color 0.15s ease, box-shadow 0.15s ease;
}
.danger-card.is-armed {
  border-color: var(--color-health-error);
  box-shadow: 0 0 0 1px color-mix(in srgb, var(--color-health-error) 25%, transparent);
}
.danger-strong {
  color: var(--color-health-error);
  font-weight: 600;
}

.danger-btn {
  padding: 0.375rem 0.875rem;
  font-size: 0.6875rem;
  font-family: inherit;
  color: var(--color-health-error);
  background: transparent;
  border: 1px solid color-mix(in srgb, var(--color-health-error) 40%, var(--color-border));
  border-radius: 0.3125rem;
  cursor: pointer;
  transition: border-color 0.15s ease, background 0.15s ease;
}
.danger-btn:hover:not(:disabled) {
  border-color: var(--color-health-error);
  background: color-mix(in srgb, var(--color-health-error) 6%, transparent);
}
.danger-btn:disabled { opacity: 0.5; cursor: not-allowed; }

.danger-confirm-btn {
  padding: 0.375rem 0.875rem;
  font-size: 0.6875rem;
  font-weight: 600;
  font-family: inherit;
  color: #1a0a0a;
  background: var(--color-health-error);
  border: 1px solid var(--color-health-error);
  border-radius: 0.3125rem;
  cursor: pointer;
  transition: background 0.15s ease;
}
.danger-confirm-btn:hover:not(:disabled) {
  background: color-mix(in srgb, var(--color-health-error) 88%, black);
}
.danger-confirm-btn:disabled { opacity: 0.6; cursor: not-allowed; }

/* Uninstall result */
.uninstall-result {
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
}
.uninstall-steps {
  margin: 0.25rem 0 0;
  padding: 0;
  list-style: none;
  display: flex;
  flex-direction: column;
  gap: 0.25rem;
  font-size: 0.6875rem;
}
.uninstall-steps li {
  display: flex;
  align-items: baseline;
  gap: 0.5rem;
}
.uninstall-steps li.ok { color: var(--color-health-ok); }
.uninstall-steps li.warn { color: var(--color-health-warning); }
.step-glyph {
  font-family: ui-monospace, "SF Mono", Menlo, monospace;
  flex-shrink: 0;
}
.step-error {
  color: var(--color-text-muted);
  font-family: ui-monospace, "SF Mono", Menlo, monospace;
  font-size: 0.625rem;
}

/* Footer */
.footer {
  margin-top: 2.5rem;
  text-align: center;
  font-size: 0.6875rem;
  color: var(--color-text-muted);
}
</style>
