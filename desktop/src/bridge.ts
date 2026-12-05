import { invoke, isTauri } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'

export type Page = 'activity' | 'trace' | 'sources' | 'hooks' | 'connection' | 'appearance'
export type Appearance = { language: number; theme: number; accent: number }
export type Connection = { device_name: string; relay: string; include_message: boolean; summary_only: boolean }
export type Delivery = {
  id: string
  tool: string
  frontend: { id: string; label: string } | null
  session_id?: string
  turn_id?: string
  occurred_at_ms: number
  state: 'queued' | 'acknowledged' | 'rejected'
  acknowledged_at_ms: number | null
  silent?: boolean
  error: string | null
}
export type Snapshot = {
  connection: Connection | null
  status: { pending: number; rejected: number; last_sent_ms: number | null; last_error: string | null }
  activity: Delivery[]
  appearance: Appearance
  capture_error: boolean
}
export type HookStatus = { tool: string; path: string | null; installed: boolean | null; error: string | null }
export type ModelMetric =
  | { kind: 'token_usage'; scope: 'latest_model_report' | 'model_step' | 'turn'; input_tokens?: number; output_tokens?: number;
      cached_input_tokens?: number; cache_write_input_tokens?: number; reasoning_output_tokens?: number; total_tokens?: number }
  | { kind: 'first_token'; scope: 'model_step' | 'turn'; elapsed_ms: number }
  | { kind: 'context_window'; used_tokens: number; capacity_tokens: number }
export type TraceEvent = {
  id: string
  tool: string
  frontend: Delivery['frontend']
  kind: string
  native_event: string
  source: string | null
  frontend_basis?: 'session_origin' | 'shared_unresolved' | 'explicit_binding'
  observed_at_ms: number
  collected_at_ms?: number
  session_id: string
  turn_id: string | null
  model: string | null
  tool_name: string | null
  call_id: string | null
  agent_id: string | null
  agent_type: string | null
  status: string | null
  started_at: number | null
  confirmation_sources: string[]
  execution_client_bindings?: string[]
  codex_exec_trigger?: boolean
  supports_local_details?: boolean
  model_metric?: ModelMetric
}
export type TraceScope = { client_id: string; session_id: string }
export type TraceClient = { id: string; label: string }
export type TraceSession = { id: string; first_at: number; last_at: number }
type TraceCursor = { at: number; seq: number }
export type TraceWindow = {
  start: number; end: number; previous: number | null; next: number | null; revision: number;
  rows: TraceEvent[]; older: TraceCursor | null; unchanged: boolean
}
export type TraceRequest = {
  scope: TraceScope; minutes: number; end: number | null; group: string;
  older: TraceCursor | null; known_revision: number | null
}
export type TraceDetail = { text: string; truncated: boolean }
export type TraceDetailPreferences = { days: number; entries: number }
export type CaptureSource = 'hook' | 'app_server' | 'rollout' | 'opencode_stream' | 'agy_stream' | 'plugin' | 'acp'
export type CaptureKey = { client: string; source: CaptureSource; action: string }
export type CaptureDecision = { capture: boolean; notify: boolean; silent?: boolean; details?: boolean }
export type CaptureRule = { key: CaptureKey; decision: CaptureDecision }
export type CaptureChange = { key: CaptureKey; before: CaptureDecision; after: CaptureDecision }
export type CaptureState = { revision: number; rules: CaptureRule[]; can_rollback: boolean }
export type Capability = {
  key: CaptureKey; native: string; zh: string; en: string
  condition_zh: string; condition_en: string
  evidence: 'runtime_inventory' | 'local_replay' | 'native_local' | 'adapter_implemented' | 'protocol_reference' | 'requires_synchronous_hook'
  editable: boolean; notify: boolean; details?: boolean
}
export type CaptureConfiguration = {
  state: CaptureState; clients: { id: string; name: string }[]; capabilities: Capability[]
}
export type CodexPassiveStatus = {
  directory: string | null
  enabled_at_ms: number | null
  tracked_files: number
  suggested_directory: string
}
export type CodexHookOperation = 'status' | 'preview' | 'install' | 'pause' | 'resume' | 'remove'
export type CodexHookProfile = {
  path: string
  default_session_directory: string
  default_session_directory_exists: boolean
  opted_in_session_directory: string | null
  legacy_completion_hook: boolean
  bindings: { event: string; title: string; installed: boolean; background: boolean; paused: boolean; matches_profile: boolean }[]
}
type CaptureEdit = { revision: number; rules: CaptureRule[] }
type WriterCheck = { device_id: string; checked_at_ms: number }

export const native = isTauri()
const minutesAgo = (minutes: number) => Date.now() - minutes * 60_000
const mock: Snapshot = {
  connection: { device_name: 'Example workstation', relay: 'https://relay.example.org', include_message: true, summary_only: false },
  status: { pending: 1, rejected: 0, last_sent_ms: minutesAgo(8), last_error: null },
  activity: [
    { id: '46e790b1-5a56-405d-8957-2f9df33a7435', tool: 'codex', frontend: { id: 'codex-cli', label: 'Codex CLI' }, occurred_at_ms: minutesAgo(2), state: 'queued', acknowledged_at_ms: null, error: null },
    { id: 'efc6432b-bb81-4c46-b54f-2fe2ae0b6701', tool: 'agy-cli', frontend: { id: 'agy-cli', label: 'Antigravity CLI' }, occurred_at_ms: minutesAgo(8), state: 'acknowledged', acknowledged_at_ms: minutesAgo(8), error: null },
    { id: '55f038b4-fb2e-4acf-b08e-1feea9bfe50a', tool: 'manual', frontend: null, occurred_at_ms: minutesAgo(22), state: 'acknowledged', acknowledged_at_ms: minutesAgo(22), error: null }
  ],
  appearance: { language: 0, theme: 0, accent: 0 }, capture_error: false,
}
const mockHooks: HookStatus[] = [
  { tool: 'codex', path: '~/.codex/hooks.json', installed: true, error: null },
  { tool: 'cursor-ide', path: '~/.cursor/hooks.json', installed: false, error: null },
  { tool: 'grok-build', path: '~/.grok/hooks/ainotify.json', installed: false, error: null },
  { tool: 'agy-cli', path: '~/.gemini/config/hooks.json', installed: false, error: null },
  { tool: 'opencode', path: '~/.config/opencode/plugins/ainotify.js', installed: false, error: null }
]
let previewPage: Page | null = null

export const bridge = {
  snapshot: async (): Promise<Snapshot> => native ? invoke('snapshot') : structuredClone(mock),
  traceClients: async (): Promise<TraceClient[]> => native ? invoke('trace_clients') : [],
  traceSessions: async (scope: TraceScope, search: string): Promise<{ rows: TraceSession[]; more: boolean }> =>
    native ? invoke('trace_sessions', { scope, search }) : { rows: [], more: false },
  traceWindow: (query: TraceRequest): Promise<TraceWindow> => invoke('trace_window', { query }),
  traceLocalDetail: (id: string): Promise<TraceDetail | null> => invoke('trace_local_detail', { id }),
  traceDetailPreferences: (preferences?: TraceDetailPreferences): Promise<TraceDetailPreferences> =>
    invoke('trace_detail_preferences', { preferences: preferences ?? null }),
  traceClearDetails: (): Promise<number> => invoke('trace_clear_details'),
  traceTurnAnchor: (scope: TraceScope, turn: string | null, deliveryId: string): Promise<number | null> =>
    invoke('trace_turn_anchor', { scope, turn, deliveryId }),
  openTrace: async (): Promise<void> => {
    if (native) return invoke('open_trace')
    window.open('?trace', 'ainotify-trace', 'width=1040,height=650')
  },
  captureConfiguration: (): Promise<CaptureConfiguration> => invoke('capture_configuration'),
  codexPassiveStatus: (): Promise<CodexPassiveStatus> => invoke('codex_passive_status'),
  codexPassiveSet: (enabled: boolean): Promise<CodexPassiveStatus> => invoke('codex_passive_set', { enabled }),
  capturePreview: (edit: CaptureEdit): Promise<CaptureChange[]> => invoke('capture_preview', { edit }),
  captureApply: (edit: CaptureEdit): Promise<CaptureState> => invoke('capture_apply', { edit }),
  captureRollback: (revision: number): Promise<CaptureState> => invoke('capture_rollback', { revision }),
  codexSharedHooks: (operation: CodexHookOperation, sessionLogs?: boolean): Promise<CodexHookProfile> =>
    invoke('codex_shared_hooks', { operation, sessionLogs }),
  hookStatus: async (): Promise<HookStatus[]> => native ? invoke('hook_status') : structuredClone(mockHooks),
  changeHook: async (key: string, action: 'install' | 'remove'): Promise<void> => {
    if (native) return invoke('change_hook', { key, action })
    const hook = mockHooks.find((item) => item.tool === key)
    if (hook) hook.installed = action === 'install'
  },
  saveConnection: async (input: Connection & { token: string }): Promise<Connection> => {
    if (native) return invoke('save_connection', { input })
    const { device_name, relay, include_message, summary_only } = input
    mock.connection = { device_name, relay, include_message, summary_only }
    return mock.connection
  },
  checkConnection: async (): Promise<WriterCheck> => native ? invoke('check_connection') : { device_id: 'preview-device', checked_at_ms: Date.now() },
  createPhoneInvitation: (relay: string, admin: string, inbox: boolean): Promise<{ code: string; expires_at_ms: number }> =>
    invoke('create_phone_invitation', { relay, admin, inbox }),
  saveAppearance: async (appearance: Appearance): Promise<void> => {
    if (native) return invoke('save_appearance', { appearance })
    mock.appearance = { ...appearance }
  },
  sendTest: async (): Promise<string> => {
    if (native) return invoke('send_test')
    const id = crypto.randomUUID()
    mock.activity.unshift({ id, tool: 'manual', frontend: null, occurred_at_ms: Date.now(), state: 'queued', acknowledged_at_ms: null, error: null })
    mock.status.pending++
    return id
  },
  navigate: async (page: Page): Promise<void> => {
    if (native) return invoke('open_page', { page })
    previewPage = page
    window.location.hash = page
  },
  destination: async (): Promise<Page | null> => native ? invoke('take_navigation') : previewPage,
  onNavigate: (callback: () => void) => native ? listen('ainotify:navigate', callback) : Promise.resolve(() => {}),
  closeTray: async (): Promise<void> => { if (native) await invoke('close_tray') },
  quit: async (): Promise<void> => { if (native) await invoke('exit_app') },
  autostartStatus: async (): Promise<boolean> => native ? invoke('autostart_status') : false,
  setAutostart: async (enabled: boolean): Promise<boolean> =>
    native ? invoke('set_autostart', { enabled }) : enabled,
}
