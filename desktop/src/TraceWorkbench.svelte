<script lang="ts">
  import { onMount, untrack } from 'svelte'
  import { bridge, type ModelMetric, type TraceClient, type TraceDetail, type TraceEvent, type TraceSession, type TraceWindow } from './bridge'
  import { readTraceView, saveTraceView, viewKey, type TraceView } from './trace-view'

  let { chinese, detached = false }: { chinese: boolean; detached?: boolean } = $props()
  const view = $state(readTraceView())
  let clients = $state<TraceClient[]>([])
  let sessions = $state<TraceSession[]>([])
  let moreSessions = $state(false)
  let search = $state('')
  let searchOpen = $state(false)
  let result = $state<TraceWindow>()
  let selected = $state('')
  let inspectorOpen = $state(false)
  let localDetail = $state<{ id: string; detail: TraceDetail | null; failed?: boolean }>()
  let detailRefresh = $state(0)
  let failure = $state('')
  let loading = $state(false)
  let appended = $state(false)
  let windowRequest = 0
  let sessionRequest = 0
  let alive = false
  const time = (value: number, date = false) => new Date(value).toLocaleString(chinese ? 'zh-CN' : 'en-GB', {
    hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit',
    ...(date ? { month: 'short', day: 'numeric' } : {}),
  })
  const visible = $derived(result?.rows ?? [])
  const inspected = $derived(visible.find(event => event.id === selected))
  const detailId = $derived(inspectorOpen && inspected?.supports_local_details ? inspected.id : '')
  const labels: Record<string, [string, string]> = {
    'session.started': ['会话开始', 'Session started'],
    'session.ended': ['会话结束', 'Session ended'],
    'session.discovered': ['发现会话', 'Session discovered'],
    'session.resumed': ['会话恢复', 'Session resumed'],
    'session.error_observed': ['观察到会话错误', 'Session error observed'],
    'turn.input': ['提交输入', 'Prompt submitted'],
    'turn.started': ['轮次开始', 'Turn started'],
    'turn.input_observed': ['观察到输入', 'Input observed'],
    'turn.cancel_requested': ['请求取消轮次', 'Turn cancellation requested'],
    'turn.stop_observed': ['观察到停止 · 待确认', 'Stop observed · pending confirmation'],
    'turn.completion_hook_observed': ['收到完成回调', 'Completion hook observed'],
    'turn.interrupt_observed': ['观察到中断', 'Interrupt observed'],
    'turn.completed': ['轮次完成', 'Turn completed'],
    'turn.failed': ['轮次失败', 'Turn failed'],
    'turn.cancelled': ['轮次取消', 'Turn interrupted'],
    'turn.waiting': ['轮次等待输入', 'Turn waiting for input'],
    'turn.limited': ['轮次达到上限', 'Turn reached a limit'],
    'turn.refused': ['轮次拒绝', 'Turn refused'],
    'model.requested': ['模型请求开始', 'Model request started'],
    'model.responded': ['模型请求结束', 'Model request ended'],
    'model.configured': ['轮次模型配置', 'Turn model configured'],
    'model.output_observed': ['观察到回复输出', 'Reply output observed'],
    'model.usage_reported': ['报告 Token 用量', 'Token usage reported'],
    'model.first_token_observed': ['报告首 Token 耗时', 'First-token time reported'],
    'model.context_reported': ['报告上下文窗口', 'Context window reported'],
    'tool.started': ['工具开始', 'Tool started'],
    'tool.completed': ['工具完成', 'Tool completed'],
    'tool.failed': ['工具失败', 'Tool failed'],
    'tool.result_observed': ['观察到工具结果', 'Tool result observed'],
    'tool.call_observed': ['观察到工具调用', 'Tool call observed'],
    'tool.output_observed': ['观察到工具返回', 'Tool output observed'],
    'permission.requested': ['请求审批', 'Permission requested'],
    'permission.responded': ['收到审批结果', 'Permission response observed'],
    'context.compacting': ['开始压缩上下文', 'Context compaction started'],
    'context.compacted': ['上下文压缩结束', 'Context compaction ended'],
    'subagent.started': ['子代理开始', 'Subagent started'],
    'subagent.completed': ['子代理结束', 'Subagent ended']
  }
  const eventLabel = (event: TraceEvent) => labels[event.kind]?.[chinese ? 0 : 1] ?? event.kind
  const executionClientName = (id: string) => id === 'codex-desktop' ? 'Codex Desktop' : id === 'codex-cli' ? 'Codex CLI' : id
  const number = (value: number) => value.toLocaleString(chinese ? 'zh-CN' : 'en-GB')
  const formatMs = (ms: number) => ms < 1000 ? `${number(ms)} ms` : `${(ms / 1000).toFixed(2)} s`
  const metricScope = (metric: ModelMetric) => {
    if (metric.kind === 'context_window') return chinese ? '会话上下文' : 'Session context'
    if (metric.scope === 'model_step') return chinese ? '模型步骤' : 'Model step'
    if (metric.scope === 'turn') return chinese ? '轮次' : 'Turn'
    return chinese ? '最近一次模型用量报告' : 'Latest model usage report'
  }

  function metricEntries(metric: ModelMetric, source: string | null): [string, string][] {
    if (metric.kind === 'first_token') return [[chinese ? '首 Token' : 'First token', formatMs(metric.elapsed_ms)]]
    if (metric.kind === 'context_window') return [
      [chinese ? '上下文已用' : 'Context used', number(metric.used_tokens)],
      [chinese ? '上下文容量' : 'Context capacity', number(metric.capacity_tokens)],
    ]
    const openCode = source === 'opencode-sse-v1' || source === 'opencode-sse-v2'
    const inputLabel = openCode ? (chinese ? '未缓存输入' : 'Uncached input') : (chinese ? '输入' : 'Input')
    const counts: [string, number | undefined][] = [
      [inputLabel, metric.input_tokens],
      [chinese ? '输出' : 'Output', metric.output_tokens],
      [chinese ? '缓存读取' : 'Cache read', metric.cached_input_tokens],
      [chinese ? '缓存写入' : 'Cache write', metric.cache_write_input_tokens],
      [chinese ? '推理输出' : 'Reasoning output', metric.reasoning_output_tokens],
      [chinese ? '报告总量' : 'Reported total', metric.total_tokens],
    ]
    return counts.flatMap(([label, count]) => count === undefined ? [] : [[label, number(count)]])
  }

  function metricSummary(metric: ModelMetric | undefined, source: string | null) {
    if (!metric) return ''
    if (metric.kind === 'context_window') return `${number(metric.used_tokens)} / ${number(metric.capacity_tokens)}`
    return metricEntries(metric, source).slice(0, 2).map(([label, value]) => `${label} ${value}`).join(' · ')
  }

  function useView(next: TraceView) {
    view.scope.client_id = next.scope.client_id
    view.scope.session_id = next.scope.session_id
    view.minutes = next.minutes
    view.group = next.group
    view.end = next.end
    view.layout = next.layout
    view.remembered = next.remembered
  }
  function apply(next: TraceView) {
    saveTraceView(next)
    useView(next)
  }
  function chooseClient(client: string) {
    search = ''
    sessions = []
    apply({ ...view, scope: { client_id: client, session_id: view.remembered[client] ?? '' }, end: null })
  }
  function chooseSession(session: string) {
    apply({ ...view, scope: { ...view.scope, session_id: session }, end: null, remembered: { ...view.remembered, [view.scope.client_id]: session } })
  }

  function changeWindow(end: number | null) {
    if (view.end === end && appended) {
      appended = false
      result = undefined
      void loadWindow()
    } else {
      apply({ ...view, end })
    }
  }

  function position(value: number) {
    if (!result) return 0
    return Math.max(0, Math.min(100, 100 * (value - result.start) / (result.end - result.start)))
  }

  function duration(event: TraceEvent) {
    if (event.started_at == null) return ''
    const elapsed = event.observed_at_ms - event.started_at
    return elapsed < 1000 ? `${elapsed} ms` : `${(elapsed / 1000).toFixed(1)} s`
  }

  async function loadClients() {
    try {
      const list = await bridge.traceClients()
      if (!alive) return
      if (JSON.stringify(clients) !== JSON.stringify(list)) clients = list
      if (list.length && !list.some(item => item.id === view.scope.client_id)) chooseClient(list[0].id)
    } catch (error) {
      if (alive) failure = String(error)
    }
  }

  async function loadSessions() {
    const request = ++sessionRequest
    const scope = $state.snapshot(view.scope)
    if (!scope.client_id) {
      sessions = []
      moreSessions = false
      return
    }
    try {
      const list = await bridge.traceSessions(scope, search.trim())
      if (!alive || request !== sessionRequest) return
      if (JSON.stringify(sessions) !== JSON.stringify(list.rows)) sessions = list.rows
      moreSessions = list.more
      if (!search && list.rows.length && !list.rows.some(item => item.id === scope.session_id)) {
        chooseSession(list.rows[0].id)
      }
    } catch (error) {
      if (alive && request === sessionRequest) failure = String(error)
    }
  }

  async function loadWindow(append = false) {
    const request = ++windowRequest
    if (!view.scope.session_id) {
      loading = false
      return
    }
    const prior = result
    if (append && !prior?.older) return
    loading = true
    try {
      const response = await bridge.traceWindow({
        scope: $state.snapshot(view.scope), minutes: view.minutes, group: view.group,
        end: append ? prior?.end ?? null : view.end,
        older: append ? prior?.older ?? null : null, known_revision: append ? null : prior?.revision ?? null,
      })
      if (!alive || request !== windowRequest) return
      if (!response.unchanged) {
        if (append && prior) response.rows = [...prior.rows, ...response.rows]
        result = response
        appended = append
      }
      failure = ''
    } catch (error) {
      if (alive && request === windowRequest) failure = String(error)
    } finally {
      if (alive && request === windowRequest) loading = false
    }
  }

  $effect(() => {
    void [view.scope.client_id, view.scope.session_id, search]
    untrack(() => { void loadSessions() })
  })
  $effect(() => {
    const id = detailId
    void detailRefresh
    if (!id) {
      localDetail = undefined
      return
    }
    let current = true
    bridge.traceLocalDetail(id).then(
      detail => { if (current) localDetail = { id, detail } },
      () => { if (current) localDetail = { id, detail: null, failed: true } },
    )
    return () => { current = false }
  })
  $effect(() => {
    void [view.scope.client_id, view.scope.session_id, view.minutes, view.group, view.end]
    selected = ''
    inspectorOpen = false
    appended = false
    result = undefined
    untrack(() => { void loadWindow() })
  })

  onMount(() => {
    alive = true
    void loadClients()
    const sync = (event: StorageEvent) => {
      if (event.key !== viewKey) return
      const next = readTraceView(event.newValue)
      if (next.scope.client_id !== view.scope.client_id) { sessions = []; search = '' }
      useView(next)
    }
    window.addEventListener('storage', sync)
    const events = window.setInterval(() => {
      if (!loading && !appended && view.end === null) void loadWindow()
    }, 1500)
    const directory = window.setInterval(() => {
      void loadClients()
      void loadSessions()
      if (detailId) detailRefresh += 1
    }, 6500)
    return () => {
      alive = false
      window.clearInterval(events)
      window.clearInterval(directory)
      window.removeEventListener('storage', sync)
    }
  })
</script>

<section class="trace-workbench" aria-label={chinese ? '会话轨迹' : 'Session trace'}>
  <div class="selectors">
    <label>{chinese ? '客户端' : 'Client'}
      <select aria-label={chinese ? '客户端' : 'Client'} value={view.scope.client_id} onchange={event => chooseClient(event.currentTarget.value)} disabled={!clients.length}>
        {#if !clients.length}<option value="">—</option>{/if}
        {#each clients as item (item.id)}<option value={item.id}>{item.label}</option>{/each}
      </select>
    </label>
    <label>{chinese ? '会话' : 'Session'}
      <select aria-label={chinese ? '会话' : 'Session'} value={view.scope.session_id} disabled={!sessions.length} onchange={event => chooseSession(event.currentTarget.value)}>
        {#if !sessions.length}<option value="">—</option>{/if}
        {#each sessions as item (item.id)}<option value={item.id}>{time(item.last_at, true)} · {item.id}</option>{/each}
      </select>
    </label>
    <button class="subtle" type="button" aria-expanded={searchOpen} aria-controls="trace-session-search" onclick={() => {
      searchOpen = !searchOpen
      if (!searchOpen) search = ''
    }}>{chinese ? '搜索会话' : 'Find session'}</button>
  </div>
  <div id="trace-session-search" hidden={!searchOpen}>
    <label>{chinese ? '会话 ID' : 'Session ID'} <input type="search" maxlength="128" bind:value={search} /></label>
    {#if moreSessions}<small>{chinese ? '已列出最近 60 个匹配项，可输入会话 ID 缩小范围。' : 'Showing the 60 latest matches. Narrow by session ID.'}</small>{/if}
  </div>

  <div class="trace-tools">
    <div class="filters">
      <label>{chinese ? '时间' : 'Time'}
        <select aria-label={chinese ? '时间' : 'Time'} value={view.minutes} onchange={event => apply({ ...view, minutes: Number(event.currentTarget.value) })}>
          {#each [5, 15, 30, 60] as minutes (minutes)}
            <option value={minutes}>{chinese ? `${minutes} 分钟` : `${minutes} minutes`}</option>
          {/each}
        </select>
      </label>
      <label>{chinese ? '事件' : 'Event'}
        <select aria-label={chinese ? '事件' : 'Event'} value={view.group} onchange={event => apply({ ...view, group: event.currentTarget.value })}>
          <option value="">{chinese ? '全部事件' : 'All events'}</option>
          <option value="turn">{chinese ? '轮次' : 'Turns'}</option>
          <option value="model">{chinese ? '模型' : 'Models'}</option>
          <option value="tool">{chinese ? '工具' : 'Tools'}</option>
          <option value="permission">{chinese ? '审批' : 'Approval'}</option>
          <option value="context">{chinese ? '上下文' : 'Context'}</option>
          <option value="subagent">{chinese ? '子代理' : 'Subagents'}</option>
          <option value="session">{chinese ? '会话' : 'Session'}</option>
        </select>
      </label>
    </div>
    <div class="views" role="group" aria-label={chinese ? '轨迹视图' : 'Trace layout'}>
      <button type="button" class="subtle" aria-pressed={view.layout === 'list'} onclick={() => apply({ ...view, layout: 'list' })}>{chinese ? '纵向流水' : 'Event list'}</button>
      <button type="button" class="subtle" aria-pressed={view.layout === 'time'} onclick={() => apply({ ...view, layout: 'time' })}>{chinese ? '横向时间线' : 'Timeline'}</button>
      {#if !detached}
        <button type="button" class="subtle" onclick={() => void bridge.openTrace().catch(error => { failure = String(error) })}>{chinese ? '独立窗口 ↗' : 'Open window ↗'}</button>
      {/if}
    </div>
  </div>
  <div class="window-tools">
    <button type="button" class="subtle" disabled={result?.previous == null} aria-label={chinese ? '上一时间窗' : 'Previous window'} onclick={() => changeWindow(result?.previous ?? null)}>‹</button>
    <small>{result?.end ? `${time(result.start, true)} – ${time(result.end, true)}` : '—'}</small>
    <button type="button" class="subtle" disabled={result?.next == null} aria-label={chinese ? '下一时间窗' : 'Next window'} onclick={() => changeWindow(result?.next ?? null)}>›</button>
    <button type="button" class="subtle" aria-pressed={view.end === null && !appended} onclick={() => changeWindow(null)}>{chinese ? '跟随最新' : 'Follow latest'}</button>
  </div>
  {#if failure}<p class="feedback error" role="alert">{failure}</p>{/if}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex (Keyboard access to both scrollbar axes.) -->
  <div class="trace-events surface" role="region" aria-label={chinese ? '执行记录' : 'Execution events'} tabindex="0">
    {#if visible.length === 0}
      <p class="empty">{loading ? (chinese ? '读取轨迹…' : 'Loading trace…') : (chinese ? '当前范围暂无轨迹事件。' : 'No trace events in this range.')}</p>
    {:else}
      <div class:timeline={view.layout === 'time'}>
        {#each visible as event (event.id)}
          <button type="button" class="trace-event" aria-pressed={selected === event.id} onclick={() => selected = event.id}>
            <time>{time(event.observed_at_ms)}</time>
            <span><strong>{eventLabel(event)}</strong><small>{[event.native_event, event.model, event.tool_name, metricSummary(event.model_metric, event.source), duration(event)].filter(Boolean).join(' · ')}</small></span>
            {#if view.layout === 'time'}
              <span class="axis" aria-hidden="true">
                {#if event.started_at != null}
                  <i class="span" style:left={position(event.started_at) + '%'} style:width={position(event.observed_at_ms) - position(event.started_at) + '%'}></i>
                {:else}
                  <i style:left={position(event.observed_at_ms) + '%'}></i>
                {/if}
              </span>
            {/if}
          </button>
        {/each}
      </div>
      {#if result?.older}<button type="button" class="subtle more-events" disabled={loading} onclick={() => loadWindow(true)}>{chinese ? '载入窗内较早事件' : 'Load older events in window'}</button>{/if}
    {/if}
  </div>

  <aside class="trace-inspector">
    <div class="inspector-bar">
      <strong>{chinese ? '事件检查器' : 'Event inspector'}</strong>
      <small>{inspected ? eventLabel(inspected) : ''}</small>
      <button type="button" class="subtle" aria-controls="trace-inspector-panel" aria-expanded={inspectorOpen} onclick={() => inspectorOpen = !inspectorOpen}>
        {inspectorOpen ? (chinese ? '折叠' : 'Collapse') : (chinese ? '展开' : 'Expand')}
      </button>
    </div>
    <div id="trace-inspector-panel" hidden={!inspectorOpen}>
      {#if inspected}
        {#if inspected.model_metric}
          <section class="model-metric" aria-label={chinese ? '模型指标' : 'Model metrics'}>
            <strong>{metricScope(inspected.model_metric)}</strong>
            <dl>
              {#each metricEntries(inspected.model_metric, inspected.source) as [label, value] (label)}
                <dt>{label}</dt><dd>{value}</dd>
              {/each}
            </dl>
          </section>
        {/if}
        {#if detailId && localDetail?.id === detailId}
          <section class="local-detail">
            <strong>{chinese ? '本机正文' : 'Local content'}</strong>
            {#if localDetail.detail}
              {#if localDetail.detail.truncated}<small>{chinese ? '仅显示前 4 KiB' : 'First 4 KiB only'}</small>{/if}
              <pre>{localDetail.detail.text}</pre>
            {:else}
              <small>{localDetail.failed
                ? (chinese ? '本机正文暂时无法读取。' : 'Local content temporarily unavailable.')
                : (chinese ? '没有可查看的本机正文。' : 'No local content available.')}</small>
            {/if}
          </section>
        {/if}
        <dl>
          <dt>{chinese ? '来源' : 'Source'}</dt><dd>{inspected.source ?? inspected.tool}</dd>
          {#if inspected.frontend_basis === 'session_origin'}
            <dt>{chinese ? '归属依据' : 'Attribution'}</dt><dd>{chinese ? '会话创建端（本机会话元数据）' : 'Session creator (local session metadata)'}</dd>
          {:else if inspected.frontend_basis === 'shared_unresolved'}
            <dt>{chinese ? '归属依据' : 'Attribution'}</dt><dd>{chinese ? '客户端入口未确认' : 'Client undetermined'}</dd>
          {:else if inspected.frontend_basis === 'explicit_binding'}
            <dt>{chinese ? '归属依据' : 'Attribution'}</dt><dd>{chinese ? '显式绑定的采集入口' : 'Explicit capture binding'}</dd>
          {/if}
          {#if inspected.execution_client_bindings?.length}
            <dt>{inspected.execution_client_bindings.length === 1
              ? (chinese ? '绑定的轮次执行入口' : 'Bound execution client')
              : (chinese ? '轮次执行入口证据冲突' : 'Conflicting execution bindings')}</dt>
            <dd>{inspected.execution_client_bindings.map(executionClientName).join(' · ')}</dd>
          {:else if inspected.source === 'codex-rollout' && ['turn.completed', 'turn.failed', 'turn.cancelled'].includes(inspected.kind)}
            <dt>{chinese ? '轮次执行入口' : 'Execution client'}</dt><dd>{chinese ? '本机会话记录未确认' : 'Unconfirmed by local session records'}</dd>
          {/if}
          {#if inspected.codex_exec_trigger}
            <dt>{chinese ? '原生轮次触发方式' : 'Native turn trigger'}</dt><dd><code>exec</code></dd>
          {/if}
          {#if inspected.confirmation_sources?.length > 1}<dt>{chinese ? '终态确认来源' : 'Terminal confirmation sources'}</dt><dd>{inspected.confirmation_sources.join(' · ')}</dd>{/if}
          <dt>{chinese ? '原生事件' : 'Native event'}</dt><dd><code>{inspected.native_event}</code></dd>
          <dt>{chinese ? '观测时间' : 'Observed at'}</dt><dd>{time(inspected.observed_at_ms, true)}</dd>
          {#if inspected.collected_at_ms != null}<dt>{chinese ? '采集时间' : 'Collected at'}</dt><dd>{time(inspected.collected_at_ms, true)}</dd>{/if}
          {#if inspected.model}<dt>{chinese ? '模型' : 'Model'}</dt><dd>{inspected.model}</dd>{/if}
          {#if inspected.tool_name}<dt>{chinese ? '工具' : 'Tool'}</dt><dd>{inspected.tool_name}</dd>{/if}
          {#if inspected.call_id}<dt>{chinese ? '调用 ID' : 'Call ID'}</dt><dd><code>{inspected.call_id}</code></dd>{/if}
          {#if inspected.agent_id}<dt>{chinese ? '子代理' : 'Subagent'}</dt><dd><code>{inspected.agent_id}</code></dd>{/if}
          {#if inspected.started_at != null}<dt>{chinese ? '观测耗时' : 'Observed duration'}</dt><dd>{duration(inspected)}</dd>{/if}
          <dt>{chinese ? '轮次' : 'Turn'}</dt><dd><code>{inspected.turn_id ?? '—'}</code></dd>
          <dt>{chinese ? '状态' : 'Status'}</dt><dd>{inspected.status ?? '—'}</dd>
        </dl>
      {:else}
        <p class="empty">{chinese ? '选择一个事件查看详情。' : 'Select an event to inspect it.'}</p>
      {/if}
    </div>
  </aside>
</section>

<style>
  .trace-workbench { flex: 1; min-height: 0; display: flex; flex-direction: column; gap: 5px; }
  .selectors, .filters { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); align-items: center; gap: 5px; }
  .selectors { grid-template-columns: minmax(0, 1fr) minmax(0, 1.5fr) auto; }
  .trace-tools, .views, .window-tools { display: flex; flex-wrap: wrap; align-items: center; gap: 5px; }
  .filters { flex: 1 1 232px; }
  label { display: grid; grid-template-columns: max-content minmax(0, 1fr); align-items: center; gap: 4px; font-size: 12px; }
  select, input { min-width: 0; border: 1px solid var(--border); border-radius: 5px; color: var(--text); background: var(--surface); padding: 3px; font-size: 12px; }
  .trace-workbench .subtle { min-height: 23px; font-size: 12px; }
  button[aria-pressed="true"] { color: var(--accent); background: var(--accent-soft); }
  .trace-events { flex: 1; min-height: 35px; overflow: auto; scrollbar-gutter: stable; overscroll-behavior: contain; }
  .timeline { min-width: 520px; }
  .trace-event { display: grid; grid-template-columns: 72px minmax(0, 1fr); align-items: start; gap: 5px; width: 100%; border: 0; border-bottom: 1px solid var(--line); padding: 5px 7px; text-align: start; background: transparent; color: var(--text); }
  .timeline .trace-event { grid-template-columns: 72px minmax(120px, .75fr) minmax(160px, 1fr); align-items: center; }
  .trace-event:not([aria-pressed="true"]):hover { background: var(--hover); }
  .trace-event time, .trace-event small { color: var(--muted); font-size: 11px; }
  .trace-event small { display: block; overflow-wrap: anywhere; }
  .trace-event strong { font-size: 12px; }
  .axis { position: relative; display: block; height: 12px; margin-inline: 6px; border-bottom: 1px solid var(--border); }
  .axis i { position: absolute; top: 3px; height: 6px; width: 6px; background: var(--accent); border-radius: 50%; }
  .axis i.span { min-width: 4px; border-radius: 3px; }
  .more-events { margin: 7px; padding: 0 8px; }
  .trace-inspector { border-top: 1px solid var(--border); }
  .inspector-bar { display: grid; grid-template-columns: max-content minmax(0, 1fr) max-content; align-items: center; gap: 6px; }
  .inspector-bar small { white-space: nowrap; text-overflow: ellipsis; overflow: hidden; }
  #trace-inspector-panel { max-height: clamp(70px, 23vh, 180px); overflow: auto; }
  .model-metric { padding: 6px; border-bottom: 1px solid var(--border); }
  .model-metric strong { display: block; }
  .model-metric dl { display: flex; align-items: baseline; flex-wrap: wrap; gap: 3px 6px; }
  .model-metric dd { margin-inline-end: 9px; font-variant-numeric: tabular-nums; }
  .local-detail { padding: 6px; border-bottom: 1px solid var(--border); }
  .local-detail small { display: block; }
  .local-detail pre { margin: 5px 0 0; max-height: 5.5em; overflow: auto; white-space: pre-wrap; overflow-wrap: anywhere; user-select: text; }
  dl { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: 4px 8px; margin: 5px; }
  dd { margin: 0; }
</style>
