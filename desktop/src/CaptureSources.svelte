<script lang="ts">
  import { onMount } from 'svelte'
  import { bridge, native, type Capability, type CaptureChange, type CaptureConfiguration, type CaptureDecision,
    type CaptureKey, type CaptureRule, type CaptureSource, type CaptureState, type CodexPassiveStatus, type TraceDetailPreferences } from './bridge'

  let { chinese, openHooks }: { chinese: boolean; openHooks: () => void } = $props()
  const text = (zh: string, en: string) => chinese ? zh : en
  const sources: Record<CaptureSource, [string, string]> = {
    hook: ['专用适配 · 原生 Hook', 'Native hook · adapter'],
    app_server: ['专用适配 · App Server', 'App Server · adapter'],
    rollout: ['专用适配 · 会话日志', 'Transcript · adapter'],
    opencode_stream: ['专用适配 · OpenCode 事件流', 'OpenCode event stream · adapter'],
    agy_stream: ['专用适配 · Antigravity 输出流', 'Antigravity output stream · adapter'],
    plugin: ['专用适配 · 插件事件', 'Plugin event · adapter'],
    acp: ['标准 ACP v1', 'Standard ACP v1'],
  }
  const evidence: Record<Capability['evidence'], [string, string]> = {
    runtime_inventory: ['原生已识别 · 触发待验', 'Discovered · live run pending'],
    local_replay: ['本机回放 · 生产接入待验', 'Replayed locally · live connection pending'],
    native_local: ['隔离环境 · 原生已验', 'Verified in an isolated native run'],
    adapter_implemented: ['独立通知适配器', 'Separate notification adapter'],
    protocol_reference: ['协议支持 · 接入待验', 'Protocol-defined · integration pending'],
    requires_synchronous_hook: ['仅同步 · 已跳过', 'Synchronous · skipped'],
  }
  const groups = [
    { id: '', name: ['全部环节', 'All stages'] },
    { id: 'session,turn', name: ['会话与轮次', 'Session and turn'] },
    { id: 'model', name: ['模型', 'Model'] },
    { id: 'tool,permission', name: ['工具与审批', 'Tools and approval'] },
    { id: 'subagent,context', name: ['子代理与维护', 'Subagents and maintenance'] },
  ] as const
  type Batch = 'enable' | 'hook' | 'passive' | 'disable' | 'local' | 'silent' | 'notify'
  const rowId = (key: CaptureKey) => [key.client, key.source, key.action].join('/')
  const pairsMatch = (a: CaptureDecision, b: CaptureDecision) =>
    a.capture === b.capture && a.notify === b.notify && Boolean(a.silent) === Boolean(b.silent) &&
    Boolean(a.details) === Boolean(b.details)
  const defaultDecision = (row: Capability): CaptureDecision => ({ capture: row.editable, notify: row.notify })
  const privateMode = (source: CaptureSource) => source === 'app_server' || source === 'rollout' || source === 'opencode_stream' || source === 'agy_stream'

  let configuration = $state<CaptureConfiguration>()
  let passive = $state<CodexPassiveStatus>()
  let detailPreferences = $state<TraceDetailPreferences>()
  let detailDays = $state<number | undefined>()
  let detailEntries = $state<number | undefined>()
  let confirmClear = $state(false)
  let draft = $state<Record<string, CaptureRule>>({})
  let client = $state('codex-desktop')
  let source = $state('')
  let group = $state('')
  let search = $state('')
  let selected = $state<string[]>([])
  let batch = $state<Batch>('enable')
  let review = $state<CaptureChange[]>()
  let busy = $state(false)
  let error = $state('')
  let feedback = $state('')
  const active = $derived(Object.fromEntries((configuration?.state.rules ?? []).map(rule => [rowId(rule.key), rule])))
  const validRetention = $derived(detailDays !== undefined && detailEntries !== undefined &&
    Number.isInteger(detailDays) && Number.isInteger(detailEntries) &&
    detailDays >= 1 && detailDays <= 30 && detailEntries >= 1 && detailEntries <= 1024)
  const draftChanges = $derived((configuration?.capabilities ?? []).filter(row => row.editable &&
    !pairsMatch(decision(row, draft), decision(row, active))).length)
  const clientName = (id: string) => configuration?.clients.find(item => item.id === id)?.name ?? id
  const rows = $derived((configuration?.capabilities ?? []).filter(row => {
    if (client && row.key.client !== client) return false
    if (source === 'passive' && !privateMode(row.key.source)) return false
    if (source && source !== 'passive' && row.key.source !== source) return false
    if (group && !group.split(',').includes(row.key.action.split('.')[0])) return false
    const haystack = [row.native, row.zh, row.en, row.key.action, ...sources[row.key.source], clientName(row.key.client)].join(' ')
    return haystack.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase())
  }))
  const selectable = $derived(rows.filter(row => row.editable))
  const picked = $derived(selectable.filter(row => selected.includes(rowId(row.key))))
  const capabilityName = (key: CaptureKey) => {
    const row = configuration?.capabilities.find(item => rowId(item.key) === rowId(key))
    return row ? text(row.zh, row.en) : key.action
  }

  function decision(row: Capability, rules: Record<string, CaptureRule>) {
    return rules[rowId(row.key)]?.decision ?? defaultDecision(row)
  }

  function setDraft(row: Capability, next: CaptureDecision, rules: Record<string, CaptureRule>) {
    const id = rowId(row.key)
    if (pairsMatch(next, defaultDecision(row))) delete rules[id]
    else rules[id] = { key: row.key, decision: next }
  }

  function resetDraft(state: CaptureState) {
    draft = Object.fromEntries(state.rules.map(rule => [rowId(rule.key), rule]))
    review = undefined
  }

  function editRow(row: Capability, next: CaptureDecision) {
    const rules = { ...draft }
    setDraft(row, next, rules)
    draft = rules
    review = undefined
    feedback = ''
  }

  function selectRow(row: Capability, include: boolean) {
    const id = rowId(row.key)
    selected = include ? [...selected, id] : selected.filter(item => item !== id)
  }

  function selectVisible(include: boolean) {
    const visibleIds = selectable.map(row => rowId(row.key))
    selected = include ? [...new Set([...selected, ...visibleIds])] : selected.filter(id => !visibleIds.includes(id))
  }

  function applyBatch() {
    const rules = { ...draft }
    for (const row of picked) {
      const current = decision(row, draft)
      if (batch === 'local' || batch === 'silent' || batch === 'notify') {
        if (row.notify && current.capture) setDraft(row, { ...current, notify: batch === 'notify', silent: batch === 'silent' }, rules)
      } else {
        if (batch === 'hook' && row.key.source !== 'hook') continue
        if (batch === 'passive' && !privateMode(row.key.source)) continue
        setDraft(row, { capture: batch !== 'disable', notify: batch !== 'disable' && current.notify,
          silent: batch !== 'disable' && current.silent, details: batch !== 'disable' && current.details }, rules)
      }
    }
    draft = rules
    review = undefined
    feedback = ''
  }

  function describeDelivery(value: CaptureDecision) {
    if (!value.capture) return text('关闭', 'Off')
    if (value.silent) return text('静默同步', 'Sync silently')
    return value.notify ? text('同步并提醒', 'Sync and notify') : text('仅本机', 'Local only')
  }

  function describe(value: CaptureDecision) {
    const mode = describeDelivery(value)
    return value.details ? `${mode} · ${text('含本机正文', 'with local content')}` : mode
  }

  function readDetailPreferences(preferences: TraceDetailPreferences) {
    detailPreferences = preferences
    detailDays = preferences.days
    detailEntries = preferences.entries
  }

  function saveDetailPreferences() {
    return run(async () => {
      if (!validRetention || detailDays === undefined || detailEntries === undefined) return
      readDetailPreferences(await bridge.traceDetailPreferences({ days: detailDays, entries: detailEntries }))
      feedback = text('本机正文留存已保存。', 'Local content retention saved.')
    })
  }

  function clearDetails() {
    return run(async () => {
      const deleted = await bridge.traceClearDetails()
      confirmClear = false
      feedback = text(`已清理 ${deleted} 条本机正文。`, `Cleared ${deleted} local content entries.`)
    })
  }

  async function run(operation: () => Promise<void>) {
    if (busy) return
    busy = true
    error = ''
    feedback = ''
    try { await operation() }
    catch (cause) { error = String(cause); review = undefined }
    finally { busy = false }
  }

  function reload() {
    return run(async () => {
      configuration = await bridge.captureConfiguration()
      resetDraft(configuration.state)
      selected = []
      passive = await bridge.codexPassiveStatus()
      readDetailPreferences(await bridge.traceDetailPreferences())
    })
  }

  function togglePassive() {
    return run(async () => {
      passive = await bridge.codexPassiveSet(!passive?.directory)
      feedback = passive.directory
        ? text('已启用 Codex 日志采集。', 'Codex transcript capture enabled.')
        : text('已停止 Codex 日志采集。', 'Codex transcript capture stopped.')
    })
  }

  function preflight() {
    return run(async () => {
      if (!configuration) return
      review = await bridge.capturePreview({ revision: configuration.state.revision, rules: Object.values(draft) })
    })
  }

  function commit(restore = false) {
    return run(async () => {
      if (!configuration) return
      const revision = configuration.state.revision
      const state = restore
        ? await bridge.captureRollback(revision)
        : await bridge.captureApply({ revision, rules: Object.values(draft) })
      configuration.state = state
      resetDraft(state)
      feedback = restore ? text('已还原上一版规则。', 'Restored the previous policy.') : text('采集规则已生效。', 'Capture policy applied.')
    })
  }

  onMount(() => { if (native) void reload() })
</script>

<section class="capture-sources" aria-label={text('采集与投递配置', 'Capture and delivery settings')}>
  {#if !native}
    <p class="muted">{text('在桌面应用中读取本机采集规则。', 'Open the desktop app to read the local capture policy.')}</p>
  {:else}
    <div class="policy-toolbar">
      <span class="policy-revision">{text('生效版本', 'Active revision')} <strong>{configuration?.state.revision ?? '—'}</strong></span>
      <span class="muted" aria-live="polite">{draftChanges} {text('项草稿改动', 'draft changes')}</span>
      <button class="subtle" type="button" onclick={openHooks}>{text('管理 Hook', 'Manage hooks')}</button>
      <button class="subtle" type="button" disabled={busy || Boolean(draftChanges)} onclick={reload}>{text('重新读取', 'Reload')}</button>
      <button class="secondary" type="button" disabled={busy || !configuration?.state.can_rollback || Boolean(draftChanges)} onclick={() => commit(true)}>
        {text('还原上一版', 'Restore previous')}
      </button>
      <button class="secondary" type="button" disabled={busy || !configuration || !draftChanges} onclick={() => configuration && resetDraft(configuration.state)}>
        {text('丢弃草稿', 'Discard draft')}
      </button>
      <button class="primary" type="button" disabled={busy || !draftChanges} onclick={preflight}>{text('预览改动', 'Preview changes')}</button>
    </div>
    {#if error}<p class="feedback error" role="alert">{error}</p>{/if}
    {#if feedback}<p class="feedback" role="status">{feedback}</p>{/if}
    {#if passive}
      <details class="surface passive-card">
        <summary>{text('Codex 无 Hook 日志采集', 'Codex transcript capture without hooks')} · {passive.directory ? text('已启用', 'Enabled') : text('已停用', 'Disabled')}</summary>
        <div class="passive-options">
          <small>{text('采集启用后的新事件。正文按下方能力表单独开启。', 'Capture new events after enrollment. Enable content separately in the capability table.')}</small>
          <button class="secondary" type="button" onclick={togglePassive} disabled={busy}>
            {passive.directory ? text('停止日志采集', 'Stop transcript capture') : text('启用日志采集', 'Enable transcript capture')}
          </button>
          <code>{passive.directory ?? passive.suggested_directory}</code>
        </div>
      </details>
    {/if}
    {#if detailPreferences}
      <details class="surface passive-card">
        <summary>{text('本机正文留存', 'Local content retention')} · {detailPreferences.days} {text('天', 'days')} · {detailPreferences.entries} {text('条', 'entries')}</summary>
        <div class="passive-options">
          <label>{text('保留天数', 'Retention days')}<input type="number" min="1" max="30" bind:value={detailDays} disabled={busy} /></label>
          <label>{text('最多条数', 'Maximum entries')}<input type="number" min="1" max="1024" bind:value={detailEntries} disabled={busy} /></label>
          <button type="button" class="secondary" onclick={saveDetailPreferences}
            disabled={busy || !validRetention || (detailDays === detailPreferences.days && detailEntries === detailPreferences.entries)}>
            {text('保存留存', 'Save retention')}
          </button>
          {#if confirmClear}
            <button type="button" class="secondary" onclick={() => confirmClear = false} disabled={busy}>{text('取消', 'Cancel')}</button>
            <button type="button" class="secondary" onclick={clearDetails} disabled={busy}>{text('确认清空正文', 'Confirm clear content')}</button>
          {:else}
            <button type="button" class="secondary" onclick={() => confirmClear = true} disabled={busy}>{text('清空正文', 'Clear content')}</button>
          {/if}
          <small>{text('正文仅供本机检查器查看。缩短留存或降低条数会清理超限正文。', 'Only the local inspector can view content. Lowering either limit removes excess content.')}</small>
        </div>
      </details>
    {/if}
    {#if configuration}
      <fieldset class="views">
        <legend>{text('能力表视图', 'Capability view')}</legend>
        <label>{text('客户端', 'Client')}
          <select aria-label={text('客户端', 'Client')} bind:value={client}>
            <option value="">{text('全部客户端', 'All clients')}</option>
            {#each configuration.clients as target (target.id)}<option value={target.id}>{target.name}</option>{/each}
          </select>
        </label>
        <label>{text('来源', 'Source')}
          <select aria-label={text('来源', 'Source')} bind:value={source}>
            <option value="">{text('全部来源', 'All sources')}</option>
            <option value="passive">{text('无侵入来源', 'Non-invasive sources')}</option>
            {#each Object.entries(sources) as [key, label] (key)}<option value={key}>{text(...label)}</option>{/each}
          </select>
        </label>
        <label>{text('执行环节', 'Stage')}
          <select aria-label={text('执行环节', 'Stage')} bind:value={group}>
            {#each groups as item (item.id)}<option value={item.id}>{text(item.name[0], item.name[1])}</option>{/each}
          </select>
        </label>
        <label>{text('搜索', 'Search')}<input type="search" aria-label={text('搜索', 'Search')} bind:value={search} /></label>
      </fieldset>

      <fieldset class="bulk" disabled={busy}>
        <legend>{text('批量操作', 'Bulk actions')}</legend>
        <label class="select-visible"><input type="checkbox" checked={selectable.length > 0 && picked.length === selectable.length}
          disabled={!selectable.length} aria-checked={picked.length > 0 && picked.length < selectable.length ? 'mixed' : undefined}
          onchange={event => selectVisible(event.currentTarget.checked)} />{text('全选当前结果', 'Select visible results')}</label>
        <select aria-label={text('批量动作', 'Bulk action')} bind:value={batch}>
          <option value="enable">{text('启用所选来源', 'Enable selected sources')}</option>
          <option value="hook">{text('启用 Hook', 'Enable hooks')}</option>
          <option value="passive">{text('启用无侵入', 'Enable non-invasive sources')}</option>
          <option value="disable">{text('关闭采集', 'Disable capture')}</option>
          <option value="local">{text('仅本机', 'Local only')}</option>
          <option value="silent">{text('静默同步', 'Sync silently')}</option>
          <option value="notify">{text('同步并提醒', 'Sync and notify')}</option>
        </select>
        <button class="secondary" type="button" disabled={!picked.length} onclick={applyBatch}>
          {text('写入草稿', 'Add to draft')} {picked.length} {text('项', 'rows')}
        </button>
        <small>{text(`${rows.length} 项可见 · ${selectable.length} 项可配置`, `${rows.length} visible · ${selectable.length} configurable`)}</small>
      </fieldset>

      {#if review}
        <section class="surface preview" aria-label={text('草稿预览', 'Draft preview')}>
          <div class="preview-heading">
            <strong>{text(`${review.length} 项待生效`, `${review.length} changes to apply`)}</strong>
            <button class="subtle" type="button" onclick={() => review = undefined}>{text('收起', 'Close')}</button>
            <button class="primary" type="button" disabled={busy || !review.length} onclick={() => commit()}>{text('应用草稿', 'Apply draft')}</button>
          </div>
          <ul>
            {#each review as change (rowId(change.key))}
              <li>{clientName(change.key.client)} · {capabilityName(change.key)} · {text(...sources[change.key.source])}
                <span>{describe(change.before)} → {describe(change.after)}</span>
              </li>
            {/each}
          </ul>
        </section>
      {/if}

      <!-- svelte-ignore a11y_no_noninteractive_tabindex (Keyboard access to internal scroll.) -->
      <div class="surface matrix" role="region" aria-label={text('采集能力和原生事件', 'Capture capabilities and native events')} tabindex="0">
        <table>
          <thead><tr>
            <th scope="col">{text('选中', 'Select')}</th>
            <th scope="col">{text('归一化动作', 'Normalized action')}</th>
            <th scope="col">{text('原生事件与来源', 'Native event and source')}</th>
            <th scope="col">{text('条件与验证', 'Condition and evidence')}</th>
            <th scope="col">{text('采集草稿', 'Capture draft')}</th>
            <th scope="col">{text('投递草稿', 'Delivery draft')}</th>
          </tr></thead>
          <tbody>
            {#each rows as row (rowId(row.key))}
              {@const current = decision(row, draft)}
              {@const live = decision(row, active)}
              <tr class:changed={row.editable && !pairsMatch(current, live)} data-capture-row={rowId(row.key)}>
                <td><input type="checkbox" aria-label={text('选中', 'Select') + ' ' + row.native}
                  disabled={busy || !row.editable} checked={selected.includes(rowId(row.key))}
                  onchange={event => selectRow(row, event.currentTarget.checked)} /></td>
                <th scope="row"><strong>{text(row.zh, row.en)}</strong><code>{row.key.action}</code>
                  {#if !client}<small>{clientName(row.key.client)}</small>{/if}
                </th>
                <td><code>{row.native}</code><small>{text(...sources[row.key.source])}</small></td>
                <td>{text(row.condition_zh, row.condition_en)}<small>{text(...evidence[row.evidence])}</small></td>
                <td>{#if row.editable}
                  <input type="checkbox" aria-label={text('采集', 'Capture') + ' ' + row.native} checked={current.capture} disabled={busy}
                    onchange={event => editRow(row, { capture: event.currentTarget.checked, notify: event.currentTarget.checked && current.notify,
                      silent: event.currentTarget.checked && current.silent, details: event.currentTarget.checked && current.details })} />
                  {#if row.details}
                    <label><input type="checkbox" aria-label={text('本机正文', 'Local content') + ' ' + row.native}
                      checked={Boolean(current.details)} disabled={busy || !current.capture}
                      onchange={event => editRow(row, { ...current, details: event.currentTarget.checked })} />
                      {text('本机正文', 'Local content')}
                    </label>
                  {/if}
                  {#if !pairsMatch(current, live)}<small>{text('当前', 'Active')} · {describe(live)}</small>{/if}
                {:else}<small>{text('只读', 'Read only')}</small>{/if}</td>
                <td>{#if row.notify && current.capture}
                  <select aria-label={text('投递', 'Delivery') + ' ' + row.native} value={current.silent ? 'silent' : current.notify ? 'notify' : 'local'} disabled={busy}
                    onchange={event => editRow(row, { ...current, notify: event.currentTarget.value === 'notify', silent: event.currentTarget.value === 'silent' })}>
                    <option value="local">{text('仅本机', 'Local only')}</option>
                    <option value="silent">{text('静默同步', 'Sync silently')}</option>
                    <option value="notify">{text('同步并提醒', 'Sync and notify')}</option>
                  </select>
                {:else}<small>{row.editable ? describeDelivery(current) : '—'}</small>{/if}</td>
              </tr>
            {:else}
              <tr><td colspan="6" class="empty">{text('没有符合筛选条件的能力。', 'No capabilities match these filters.')}</td></tr>
            {/each}
          </tbody>
        </table>
      </div>
      <small>{text('规则作用于新的生命周期事件。同一客户端的多个来源确认同一轮次时，静默同步优先。已入队的投递保留原方式。',
        'Rules apply to new lifecycle events. Silent sync takes precedence when sources confirm the same turn for a client. Queued events keep their delivery mode.')}</small>
    {/if}
  {/if}
</section>

<style>
  .capture-sources { display: flex; flex: 1; flex-direction: column; gap: 7px; min-height: 0; font-size: 12px; }
  .policy-toolbar, .bulk, .preview-heading { display: flex; align-items: center; gap: 7px; flex-wrap: wrap; }
  .policy-toolbar .subtle, .capture-sources button { font-size: 12px; min-height: 27px; }
  .policy-revision { white-space: nowrap; }
  .passive-card { padding: 4px 8px; }
  .passive-card summary { cursor: pointer; }
  .passive-options { display: flex; align-items: center; flex-wrap: wrap; gap: 5px 9px; padding-top: 6px; }
  .passive-options code { flex-basis: 100%; }
  fieldset { min-width: 0; border: 1px solid var(--border); border-radius: 8px; margin: 0; padding: 6px 8px 8px; }
  legend { color: var(--muted); }
  .views { display: grid; grid-template-columns: repeat(4, minmax(105px, 1fr)); gap: 7px; }
  label { display: flex; align-items: center; gap: 4px; }
  .views label { flex-wrap: wrap; }
  .views :is(select, input) { flex: 1; }
  .capture-sources select, .capture-sources :is(input[type='search'], input[type='number']) { min-width: 0; max-width: 100%; border: 1px solid var(--border); border-radius: 5px; padding: 4px; color: var(--text); background: var(--surface); font-size: 12px; }
  .capture-sources input[type='checkbox'] { accent-color: var(--accent); flex: 0 0 auto; }
  .capture-sources .preview { padding: 6px 8px; }
  .preview-heading strong { margin-inline-end: auto; }
  .preview ul { max-height: 100px; overflow: auto; padding-inline-start: 20px; margin: 4px 0 0; }
  .preview li span { margin-inline-start: 8px; font-weight: 650; }
  .matrix { flex: 1; min-height: 66px; overflow: auto; scrollbar-gutter: stable; overscroll-behavior: contain; }
  table { border-collapse: separate; border-spacing: 0; width: 100%; min-width: 705px; }
  th, td { padding: 5px 8px; border-bottom: 1px solid var(--line); text-align: start; vertical-align: top; }
  thead th { position: sticky; top: 0; background: var(--surface); color: var(--muted); z-index: 1; white-space: nowrap; }
  tbody :is(code, small) { display: block; }
  tbody th { font-weight: 530; }
  tbody tr.changed { background: var(--accent-soft); }
  tbody .empty { color: var(--muted); }
  @media (max-width: 710px) { .views { grid-template-columns: repeat(2, minmax(0, 1fr)); } }
</style>
