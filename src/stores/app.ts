import { defineStore } from "pinia";
import { ref, computed } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  Memory,
  Topic,
  SearchHit,
  BootstrapStatus,
  McpStatus,
  HookStatus,
  SetupResult,
  OrganizerReport,
  OrganizerProgress,
  DreamReport,
  DreamProgress,
  DreamProposal,
  OrganizerConfigDir,
} from "@/types";
import { useTauri } from "@/composables/useTauri";

export const useAppStore = defineStore("app", () => {
  const tauri = useTauri();

  // Status
  const bootstrap = ref<BootstrapStatus | null>(null);
  const mcpStatus = ref<McpStatus | null>(null);
  const hookStatus = ref<HookStatus | null>(null);

  // Data
  const topics = ref<Topic[]>([]);
  const memories = ref<Memory[]>([]); // flat list for current topic view
  const searchResults = ref<SearchHit[]>([]);
  const searchQuery = ref("");
  const lastSetupReport = ref<SetupResult | null>(null);

  // UI state
  const loading = ref(false);
  const searching = ref(false);
  const settingUp = ref(false);
  const organizing = ref(false);
  const organizeProgress = ref<OrganizerProgress | null>(null);
  const autoOrganize = ref(false);
  const splitThreshold = ref(15);
  const organizerConfigDir = ref<OrganizerConfigDir | null>(null);
  const lastOrganizeReport = ref<OrganizerReport | null>(null);
  const error = ref<string | null>(null);

  // Dream state (persists across navigation)
  const dreaming = ref(false);
  const dreamProgress = ref<DreamProgress | null>(null);
  const lastDreamReport = ref<DreamReport | null>(null);
  const dreamProposals = ref<DreamProposal[]>([]);
  const dreamError = ref<string | null>(null);

  // Polling for external changes (e.g. MCP server adding memories)
  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let progressUnlisten: UnlistenFn | null = null;
  let dreamUnlisten: UnlistenFn | null = null;
  let setupUnlisten: UnlistenFn | null = null;
  const lastKnownCount = ref(0);

  // Computed
  const totalMemories = computed(() => bootstrap.value?.memory_count ?? 0);
  const needsSetup = computed(
    () =>
      !bootstrap.value?.managed_section_present ||
      (bootstrap.value?.memory_count ?? 0) === 0,
  );
  const needsMcpRegistration = computed(
    () => !(mcpStatus.value?.registered ?? false),
  );

  // Actions
  async function loadStatus() {
    try {
      const [b, m, h] = await Promise.all([
        tauri.getBootstrapStatus(),
        tauri.getMcpServerStatus(),
        tauri.getHookStatus(),
      ]);
      bootstrap.value = b;
      mcpStatus.value = m;
      hookStatus.value = h;
    } catch (e) {
      error.value = `Status check failed: ${e}`;
    }
  }

  async function enableHook() {
    try {
      await tauri.installHook();
      await loadStatus();
    } catch (e) {
      error.value = String(e);
    }
  }

  async function disableHook() {
    try {
      await tauri.uninstallHook();
      await loadStatus();
    } catch (e) {
      error.value = String(e);
    }
  }

  async function loadTopics() {
    loading.value = true;
    try {
      topics.value = await tauri.listTopics();
    } catch (e) {
      error.value = String(e);
    } finally {
      loading.value = false;
    }
  }

  async function loadMemoriesByTopic(topic: string) {
    loading.value = true;
    try {
      memories.value = await tauri.listMemoriesByTopic(topic);
    } catch (e) {
      error.value = String(e);
    } finally {
      loading.value = false;
    }
  }

  async function loadAllMemories() {
    loading.value = true;
    try {
      memories.value = await tauri.listMemories();
    } catch (e) {
      error.value = String(e);
    } finally {
      loading.value = false;
    }
  }

  async function search(query: string) {
    searchQuery.value = query;
    if (!query.trim()) {
      searchResults.value = [];
      return;
    }
    searching.value = true;
    try {
      searchResults.value = await tauri.searchMemories(query.trim(), 20);
    } catch (e) {
      error.value = String(e);
      searchResults.value = [];
    } finally {
      searching.value = false;
    }
  }

  async function runSetup() {
    settingUp.value = true;
    error.value = null;
    try {
      lastSetupReport.value = await tauri.runFirstTimeSetup();
      await loadStatus();
      await loadTopics();
      // Kick off initial organize pass in background if we have memories
      if (totalMemories.value > 0 && autoOrganize.value) {
        runOrganize(); // fire and forget
      }
    } catch (e) {
      error.value = String(e);
      throw e;
    } finally {
      settingUp.value = false;
    }
  }

  async function registerMcp() {
    try {
      await tauri.registerMcpServer();
      await loadStatus();
    } catch (e) {
      error.value = String(e);
      throw e;
    }
  }

  async function unregisterMcp() {
    try {
      await tauri.unregisterMcpServer();
      await loadStatus();
    } catch (e) {
      error.value = String(e);
      throw e;
    }
  }

  async function runOrganize(force = false) {
    if (organizing.value) return;
    organizing.value = true;
    organizeProgress.value = {
      phase: "starting",
      message: "Starting organizer",
      current: 0,
      total: 0,
    };
    error.value = null;
    try {
      lastOrganizeReport.value = await tauri.runOrganizePass(force);
      await loadStatus();
      await loadTopics();
      await loadDreamProposals();
    } catch (e) {
      error.value = String(e);
    } finally {
      organizing.value = false;
      organizeProgress.value = null;
    }
  }

  async function undoLast() {
    try {
      await tauri.undoLastOrganize();
      await loadStatus();
      await loadTopics();
    } catch (e) {
      error.value = String(e);
      throw e;
    }
  }

  async function loadAutoOrganize() {
    try {
      autoOrganize.value = await tauri.getAutoOrganize();
    } catch (e) {
      console.error("load auto-organize setting:", e);
    }
  }

  async function setAutoOrganizeEnabled(enabled: boolean) {
    autoOrganize.value = enabled;
    try {
      await tauri.setAutoOrganize(enabled);
    } catch (e) {
      error.value = String(e);
    }
  }

  async function loadSplitThreshold() {
    try {
      splitThreshold.value = await tauri.getSplitThreshold();
    } catch (e) {
      console.error("load split threshold:", e);
    }
  }

  async function setSplitThresholdValue(threshold: number) {
    try {
      await tauri.setSplitThreshold(threshold);
      splitThreshold.value = threshold;
    } catch (e) {
      error.value = String(e);
      throw e;
    }
  }

  /** Start or stop using the app with one Claude profile. */
  async function setProfileEnabled(path: string, enabled: boolean) {
    try {
      await tauri.setClaudeProfileEnabled(path, enabled);
    } finally {
      // Refresh even on failure: the selection is saved before the install
      // runs, so the lists must show what actually happened.
      await loadStatus();
      await loadOrganizerConfigDir();
    }
  }

  async function loadOrganizerConfigDir() {
    try {
      organizerConfigDir.value = await tauri.getOrganizerConfigDir();
    } catch (e) {
      console.error("load organizer config dir:", e);
    }
  }

  async function setOrganizerConfigDirPath(path: string) {
    try {
      await tauri.setOrganizerConfigDir(path);
      await loadOrganizerConfigDir();
    } catch (e) {
      error.value = String(e);
      throw e;
    }
  }

  async function checkForChanges() {
    try {
      const count = await tauri.memoryCount();
      if (count !== lastKnownCount.value) {
        lastKnownCount.value = count;
        // Refresh bootstrap status (updates totalMemories)
        const b = await tauri.getBootstrapStatus();
        bootstrap.value = b;
        // Refresh topics list
        await loadTopics();
      }
    } catch {
      // Silently ignore polling errors
    }
  }

  function startPolling() {
    stopPolling();
    pollTimer = setInterval(checkForChanges, 5000);
  }

  function stopPolling() {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
    if (progressUnlisten) {
      progressUnlisten();
      progressUnlisten = null;
    }
    if (dreamUnlisten) {
      dreamUnlisten();
      dreamUnlisten = null;
    }
    if (setupUnlisten) {
      setupUnlisten();
      setupUnlisten = null;
    }
  }

  // The first-run setup runs in the background after the window has opened,
  // so the status read at startup can be from before it finished.
  async function startSetupListener() {
    if (setupUnlisten) return;
    setupUnlisten = await listen("setup-finished", async () => {
      await loadStatus();
      if (!needsSetup.value && !pollTimer) {
        lastKnownCount.value = totalMemories.value;
        await loadTopics();
        pollTimer = setInterval(checkForChanges, 5000);
      }
    });
  }

  async function startProgressListener() {
    if (progressUnlisten) return;
    progressUnlisten = await listen<OrganizerProgress>(
      "organizer:progress",
      (event) => {
        organizeProgress.value = event.payload;
      },
    );
  }

  async function startDreamListener() {
    if (dreamUnlisten) return;
    dreamUnlisten = await listen<DreamProgress>("dreamer:progress", (event) => {
      dreamProgress.value = event.payload;
    });
  }

  async function runDream() {
    if (dreaming.value) return;
    dreaming.value = true;
    dreamError.value = null;
    dreamProgress.value = null;
    try {
      lastDreamReport.value = await tauri.runDreamPass();
      dreamProposals.value = await tauri.listDreamProposals();
    } catch (e) {
      dreamError.value = String(e);
    } finally {
      dreaming.value = false;
      dreamProgress.value = null;
    }
  }

  async function loadDreamProposals() {
    try {
      dreamProposals.value = await tauri.listDreamProposals();
    } catch (e) {
      dreamError.value = String(e);
    }
  }

  async function settleDreamProposal(id: string, action: () => Promise<void>) {
    dreamError.value = null;
    try {
      await action();
      dreamProposals.value = dreamProposals.value.filter((p) => p.id !== id);
    } catch (e) {
      dreamError.value = String(e);
      await loadDreamProposals();
      throw e;
    }
  }

  async function applyDreamProposal(id: string) {
    await settleDreamProposal(id, () => tauri.applyDreamProposal(id));
  }

  async function dismissDreamProposal(id: string) {
    await settleDreamProposal(id, () => tauri.dismissDreamProposal(id));
  }

  async function resolveConflictProposal(id: string, keepId: string) {
    await settleDreamProposal(id, () => tauri.resolveConflictProposal(id, keepId));
  }

  async function initialize() {
    // Before the first status read: a setup that finishes in between would
    // otherwise go unnoticed and leave the dashboard on its first answer.
    await startSetupListener();
    await loadStatus();
    await loadAutoOrganize();
    await loadSplitThreshold();
    await loadOrganizerConfigDir();
    await startProgressListener();
    await startDreamListener();
    await loadDreamProposals();
    if (!needsSetup.value) {
      lastKnownCount.value = totalMemories.value;
      await loadTopics();
      startPolling();
    }
  }

  return {
    // state
    bootstrap,
    mcpStatus,
    hookStatus,
    topics,
    memories,
    searchResults,
    searchQuery,
    lastSetupReport,
    lastOrganizeReport,
    autoOrganize,
    splitThreshold,
    organizerConfigDir,
    loading,
    searching,
    settingUp,
    organizing,
    organizeProgress,
    error,
    // computed
    totalMemories,
    needsSetup,
    needsMcpRegistration,
    // actions
    loadStatus,
    loadTopics,
    loadMemoriesByTopic,
    loadAllMemories,
    search,
    runSetup,
    registerMcp,
    unregisterMcp,
    runOrganize,
    undoLast,
    loadAutoOrganize,
    setAutoOrganizeEnabled,
    loadSplitThreshold,
    setSplitThresholdValue,
    loadOrganizerConfigDir,
    setOrganizerConfigDirPath,
    setProfileEnabled,
    enableHook,
    disableHook,
    initialize,
    stopPolling,
    lastKnownCount,
    // dream
    dreaming,
    dreamProgress,
    lastDreamReport,
    dreamProposals,
    dreamError,
    runDream,
    loadDreamProposals,
    applyDreamProposal,
    dismissDreamProposal,
    resolveConflictProposal,
  };
});
