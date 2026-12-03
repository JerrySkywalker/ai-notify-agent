<script lang="ts">
  import { onMount } from 'svelte'
  import { bridge, type TraceEvent } from './bridge'

  let { chinese }: { chinese: boolean } = $props()
  let rows = $state<TraceEvent[]>([])
  let client = $state('')
  let session = $state('')
  let range = $state('15')
  let group = $state('')
  let layout = $state<'list' | 'time'>('list')
  let selected = $state('')
  let inspectorOpen = $state(false)
  let failure = $state('')
  let busy = false
  const clientId = (event: TraceEvent) => event.frontend?.id ?? event.tool
  const time = (value: number) => new Date(value).toLocaleTimeString(chinese ? 'zh-CN' : 'en-GB', { hour12: false })
  const clients = $derived([...new Map(rows.map(event => [clientId(event), event.frontend?.label ?? event.tool]))])
  const sessions = $derived([...new Set(rows.filter(event => clientId(event) === client).map(event => event.session_id))])
  const inSession = $derived(rows.filter(event => clientId(event) === client && event.session_id === session))
  const end = $derived(inSession[0]?.observed_at_ms ?? 0)
  const start = $derived(range === 'all' ? inSession.at(-1)?.observed_at_ms ?? end : end - Number(range) * 60_000)
  const visible = $derived(inSession.filter(event => event.observed_at_ms >= start && (!group || event.kind.startsWith(group + '.'))))
  const inspected = $derived(visible.find(event => event.id === selected))
  const scope = new Map<string, string>()
  const labels: Record<string, [string, string]> = {
    'session.started': ['会话开始', 'Session started'],
    'session.resumed': ['会话恢复', 'Session resumed'],
    'turn.input': ['提交输入', 'Prompt submitted'],
    'turn.stop_observed': ['观察到停止 · 待确认', 'Stop observed · pending confirmation'],
    'turn.interrupt_observed': ['观察到中断', 'Interrupt observed'],
    'turn.completed': ['轮次完成', 'Turn completed'],
    'turn.failed': ['轮次失败', 'Turn failed'],
    'turn.cancelled': ['轮次取消', 'Turn interrupted'],
    'model.requested': ['模型请求开始', 'Model request started'],
    'model.responded': ['模型请求结束', 'Model request ended'],
    'tool.started': ['工具开始', 'Tool started'],
    'tool.result_observed': ['观察到工具结果', 'Tool result observed'],
    'permission.requested': ['请求审批', 'Permission requested'],
    'context.compacting': ['开始压缩上下文', 'Context compaction started'],
    'context.compacted': ['上下文压缩结束', 'Context compaction ended'],
    'subagent.started': ['子代理开始', 'Subagent started'],
    'subagent.completed': ['子代理结束', 'Subagent ended']
  }
  const eventLabel = (event: TraceEvent) => labels[event.kind]?.[chinese ? 0 : 1] ?? event.kind

  function choose(next: string) {
    client = next
    const available = [...new Set(rows.filter(event => clientId(event) === next).map(event => event.session_id))]
    session = available.find(value => value === scope.get(next)) ?? available[0] ?? ''
    selected = ''
    inspectorOpen = false
  }

  async function refresh() {
    if (busy) return
    busy = true
    try {
      rows = await bridge.traceRecent()
      if (rows.length && !clients.some(([id]) => id === client)) choose(clientId(rows[0]))
      if (session && !sessions.includes(session)) choose(client)
      failure = ''
    } catch (error) {
      failure = String(error)
    } finally {
      busy = false
    }
  }

  onMount(() => {
    void refresh()
    const timer = window.setInterval(refresh, 2000)
    return () => window.clearInterval(timer)
  })
</script>

<section class="trace-workbench" aria-label={chinese ? '会话轨迹' : 'Session trace'}>
  <div class="selectors">
    <label>{chinese ? '客户端' : 'Client'}
      <select value={client} onchange={event => choose(event.currentTarget.value)} disabled={!clients.length}>
        {#if !clients.length}<option value="">—</option>{/if}
        {#each clients as [id, label] (id)}<option value={id}>{label}</option>{/each}
      </select>
    </label>
    <label>{chinese ? '会话' : 'Session'}
      <select value={session} disabled={!sessions.length} onchange={event => {
        session = event.currentTarget.value
        scope.set(client, session)
        selected = ''
        inspectorOpen = false
      }}>
        {#if !sessions.length}<option value="">—</option>{/if}
        {#each sessions as item (item)}<option value={item}>{item}</option>{/each}
      </select>
    </label>
  </div>

  <div class="trace-tools">
    <div class="filters">
      <label>{chinese ? '时间' : 'Time'}
        <select bind:value={range}>
          <option value="5">{chinese ? '5 分钟窗口' : '5 minutes'}</option>
          <option value="15">{chinese ? '15 分钟窗口' : '15 minutes'}</option>
          <option value="60">{chinese ? '60 分钟窗口' : '60 minutes'}</option>
          <option value="all">{chinese ? '已载入事件' : 'Loaded events'}</option>
        </select>
      </label>
      <label>{chinese ? '事件' : 'Event'}
        <select bind:value={group}>
          <option value="">{chinese ? '全部事件' : 'All events'}</option>
          <option value="turn">{chinese ? '轮次' : 'Turns'}</option>
          <option value="model">{chinese ? '模型' : 'Models'}</option>
          <option value="tool">{chinese ? '工具' : 'Tools'}</option>
          <option value="permission">{chinese ? '审批' : 'Approval'}</option>
        </select>
      </label>
    </div>
    <div class="views" role="group" aria-label={chinese ? '轨迹视图' : 'Trace layout'}>
      <button type="button" class="subtle" aria-pressed={layout === 'list'} onclick={() => layout = 'list'}>{chinese ? '纵向流水' : 'Event list'}</button>
      <button type="button" class="subtle" aria-pressed={layout === 'time'} onclick={() => layout = 'time'}>{chinese ? '横向时间线' : 'Timeline'}</button>
    </div>
  </div>
  {#if failure}<p class="feedback error" role="alert">{failure}</p>{/if}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex (Keyboard access to both scrollbar axes.) -->
  <div class="trace-events surface" role="region" aria-label={chinese ? '执行记录' : 'Execution events'} tabindex="0">
    {#if visible.length === 0}
      <p class="empty">{chinese ? '当前范围暂无轨迹事件。' : 'No trace events in this range.'}</p>
    {:else}
      <div class:timeline={layout === 'time'}>
        {#each visible as event (event.id)}
          <button type="button" class="trace-event" aria-pressed={selected === event.id} onclick={() => selected = event.id}>
            <time>{time(event.observed_at_ms)}</time>
            <span><strong>{eventLabel(event)}</strong><small>{[event.native_event, event.model || event.tool_name].filter(Boolean).join(' · ')}</small></span>
            {#if layout === 'time'}
              <span class="axis" aria-hidden="true">
                <i style:left={((event.observed_at_ms - start) / Math.max(1, end - start)) * 100 + '%'}></i>
              </span>
            {/if}
          </button>
        {/each}
      </div>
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
        <dl>
          <dt>{chinese ? '来源' : 'Source'}</dt><dd>{inspected.source ?? inspected.tool}</dd>
          <dt>{chinese ? '原生事件' : 'Native event'}</dt><dd><code>{inspected.native_event}</code></dd>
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
  .selectors, .filters { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 5px; }
  .trace-tools, .views { display: flex; flex-wrap: wrap; align-items: center; gap: 5px; }
  .filters { flex: 1 1 232px; }
  label { display: grid; grid-template-columns: max-content minmax(0, 1fr); align-items: center; gap: 4px; font-size: 12px; }
  select { min-width: 0; border: 1px solid var(--border); border-radius: 5px; color: var(--text); background: var(--surface); padding: 3px; font-size: 12px; }
  .views button, .inspector-bar button { font-size: 12px; }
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
  .trace-inspector { border-top: 1px solid var(--border); }
  .inspector-bar { display: grid; grid-template-columns: max-content minmax(0, 1fr) max-content; align-items: center; gap: 6px; }
  .inspector-bar small { white-space: nowrap; text-overflow: ellipsis; overflow: hidden; }
  #trace-inspector-panel { max-height: clamp(70px, 23vh, 180px); overflow: auto; }
  dl { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: 4px 8px; margin: 5px; }
  dd { margin: 0; }
</style>
