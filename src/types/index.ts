export type MemoryKind = "user" | "feedback" | "project" | "reference";

export interface OrganizerProgress {
  phase:
    | "starting"
    | "classify"
    | "relate"
    | "dedup"
    | "consolidate"
    | "done";
  message: string;
  current: number;
  total: number;
}

export interface Memory {
  id: string;
  title: string;
  description: string;
  content: string;
  memory_type: string | null;
  topic: string | null;
  source: string | null;
  project: string | null;
  created_at: number;
  updated_at: number;
  access_count: number;
  /** Set while the memory is archived: kept, but out of recall. */
  archived_at?: number | null;
  expires_at?: number | null;
}

export interface Topic {
  name: string;
  description: string | null;
  color: string | null;
  created_at: number;
  memory_count: number;
}

export interface SearchHit {
  id: string;
  title: string;
  description: string;
  snippet: string;
  topic: string | null;
  memory_type: string | null;
  project: string | null;
  score: number;
}

export interface ConfigDirStatus {
  path: string;
  label: string;
  claude_md_present: boolean;
  managed_section_present: boolean;
  permissions_granted: boolean;
  /** The stock ~/.claude profile. */
  is_default: boolean;
  /** The app is in use with this profile. */
  selected: boolean;
}

export interface BootstrapStatus {
  config_dirs: ConfigDirStatus[];
  memory_count: number;
  ingestion_done: boolean;
  claude_code_installed: boolean;
  claude_cli_available: boolean;
  startup_errors: string[];
  // back-compat fields
  claude_md_exists: boolean;
  claude_md_path: string;
  managed_section_present: boolean;
}

export interface AuthStatus {
  logged_in: boolean;
  config_dir: string;
  email: string | null;
  org_name: string | null;
  auth_method: string | null;
  error: string | null;
}

export interface OrganizerConfigDir {
  configured: string;
  effective: string;
}

export const ERR_NO_CLAUDE_INSTALL = "NO_CLAUDE_INSTALL";
export const ERR_NO_CLAUDE_CLI = "NO_CLAUDE_CLI";

export interface IngestionReport {
  files_scanned: number;
  memories_imported: number;
  memories_skipped: number;
  errors: string[];
}

export interface ConfigDirRegistration {
  label: string;
  path: string;
  success: boolean;
  error: string | null;
}

export interface SetupResult {
  bootstrap: BootstrapStatus;
  ingestion: IngestionReport;
  mcp_registrations: ConfigDirRegistration[];
}

export interface ConfigDirMcpStatus {
  label: string;
  path: string;
  registered: boolean;
}

export interface McpStatus {
  registered: boolean;
  binary_path: string;
  per_config: ConfigDirMcpStatus[];
}

export interface ConfigDirHookStatus {
  label: string;
  path: string;
  installed: boolean;
}

export interface HookStatus {
  enabled: boolean;
  per_config: ConfigDirHookStatus[];
}

export interface MemoryEdge {
  id: number;
  source_id: string;
  target_id: string;
  edge_type: string;
  weight: number;
  source_origin: string;
  created_at: number;
  updated_at: number;
}

export interface RelatedMemoryEntry {
  edge: MemoryEdge;
  memory: Memory;
}

export interface RelatedMemoriesResponse {
  edges: MemoryEdge[];
  related: RelatedMemoryEntry[];
}

export interface RepoEdge {
  id: number;
  source_repo: string;
  target_repo: string;
  relationship_type: string;
  evidence: string;
  namespace: string;
  weight: number;
  created_at: number;
  updated_at: number;
}

export interface RepoGraph {
  nodes: string[];
  edges: RepoEdge[];
  namespaces: string[];
}

export interface ScanProposal {
  source_repo: string;
  target_repo: string;
  relationship_type: string;
  evidence: string;
}

export type DateFilter = "all" | "7d" | "30d" | "90d";

export interface DreamProposal {
  id: string;
  proposal_type: "new" | "stale" | "conflict" | "abstract";
  title: string;
  content: string;
  description: string;
  memory_type: string;
  reasoning: string;
  target_memory_id: string | null;
  related_memory_id: string | null;
  /** The episodic memories an "abstract" proposal would replace. */
  source_ids?: string[];
  status: "pending" | "applied" | "dismissed";
  created_at: number;
}

export interface DreamReport {
  new_proposals: number;
  stale_flags: number;
  transcripts_reviewed: number;
  errors: string[];
}

export interface DreamProgress {
  phase: string;
  message: string;
  current: number;
  total: number;
}

export interface OrganizerReport {
  classified_count: number;
  new_topics_created: string[];
  merged_count: number;
  edges_created: number;
  consolidated_topics: string[];
  split_topics: string[];
  conflicts_raised?: number;
  conflicts_auto_resolved?: number;
  conflicts_dropped?: number;
  conflicts_waiting?: number;
  snapshots_archived?: number;
  abstractions_proposed?: number;
  errors: string[];
}

export interface HistoryEntry {
  id: number;
  action: string;
  timestamp: number;
  snapshot: string;
}

export interface UninstallStep {
  label: string;
  success: boolean;
  error: string | null;
}

export interface UninstallReport {
  steps: UninstallStep[];
  data_dir_removed: boolean;
  data_dir_path: string;
}

export interface LaunchAtLogin {
  /** False where the app cannot register itself (everything but Windows). */
  supported: boolean;
  enabled: boolean;
}

export interface ExportSummary {
  path: string;
  memory_count: number;
  bytes_written: number;
}

export type ImportMode = "merge" | "replace";

export interface EmbeddingStatus {
  enabled: boolean;
  is_downloading: boolean;
  model_ready: boolean;
  indexed_count: number;
  total_count: number;
  is_sweeping: boolean;
}

export interface ImportReport {
  memories_added: number;
  memories_skipped: number;
  topics_added: number;
  edges_added: number;
  edges_skipped: number;
  errors: string[];
}

// ── Changing workplace ───────────────────────────────────────────────────────

export interface ProjectCount {
  /** The project scope as stored on its memories. */
  project: string;
  name: string;
  /** The folder the repository sits in. */
  parent: string;
  count: number;
}

export interface WorkplacePreview {
  live: number;
  archived: number;
  /** Live memories scoped to no repository: the ones Claude has to sort. */
  unscoped: number;
  projects: ProjectCount[];
  batch_size: number;
}

export interface WorkplaceMove {
  id: string;
  label: string;
  description: string;
  projects: string[];
  rescue: boolean;
  /** "running" also covers a move that was stopped before it finished. */
  status: "running" | "done" | "undone";
  created_at: number;
  finished_at: number | null;
}

export interface WorkplaceCounts {
  archived: number;
  kept: number;
  unsure: number;
  rescued: number;
}

export interface WorkplaceSummary {
  move: WorkplaceMove;
  /** Claude is sorting right now. */
  active: boolean;
  pending: number;
  counts: WorkplaceCounts;
  errors: string[];
}

export interface UnsureItem {
  memory: Memory;
  reason: string;
}

export interface ArchivedPage {
  total: number;
  memories: Memory[];
}
