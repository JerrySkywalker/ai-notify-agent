import type { TraceScope } from './bridge'

export const viewKey = 'ainotify.trace.view'
export type TraceView = {
  scope: TraceScope
  minutes: number
  group: string
  end: number | null
  layout: 'list' | 'time'
  remembered: Record<string, string>
}

export function readTraceView(value = localStorage.getItem(viewKey)): TraceView {
  const defaults: TraceView = { scope: { client_id: '', session_id: '' }, minutes: 15, group: '', end: null, layout: 'list', remembered: {} }
  try {
    return value ? { ...defaults, ...JSON.parse(value) } : defaults
  } catch {
    return defaults
  }
}

export function saveTraceView(view: TraceView) {
  localStorage.setItem(viewKey, JSON.stringify(view))
}
