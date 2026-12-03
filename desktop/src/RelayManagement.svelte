<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'

  let { relay, chinese }: { relay: string; chinese: boolean } = $props()
  type Mode = 'full' | 'summary' | 'metadata'
  type Limit = 'max_body_bytes' | 'keep_days' | 'max_events' | 'max_event_bytes' | 'delivery_days'
  type Policy = Record<Limit, number | null | undefined> & { body_mode: Mode }
  type Status = { revision: number; policy: Policy; event_bytes: number; database_bytes: number | null; wal_bytes: number | null; pending_deliveries: number; failed_deliveries: number }
  type Impact = { events: number; event_bytes: number; deliveries: number }
  type Device = { id: string; name: string; role: string; expires_at_ms: number }
  type ManagementError = { status?: number; message?: string }

  const fields: { key: Limit; en: string; zh: string; min: number; max: number }[] = [
    { key: 'max_body_bytes', en: 'Maximum reply bytes', zh: '单条正文最大字节', min: 1, max: 131072 },
    { key: 'keep_days', en: 'Event retention days', zh: '事件保留天数', min: 1, max: 36500 },
    { key: 'max_events', en: 'Maximum events', zh: '事件最大条数', min: 1, max: 100000000 },
    { key: 'max_event_bytes', en: 'Event payload budget (bytes)', zh: '事件数据预算（字节）', min: 4096, max: 1099511627776 },
    { key: 'delivery_days', en: 'Completed push history days', zh: '已结束推送记录保留天数', min: 1, max: 36500 },
  ]

  let open = $state(false)
  let token = $state('')
  let status = $state<Status>()
  let policy = $state<Policy>()
  let impact = $state<Impact>()
  let devices = $state<Device[]>()
  let revoke = $state<string>()
  let busy = $state(false)
  let message = $state('')
  let generation = 0
  const cleanupNeeded = $derived(Boolean(impact && (impact.events > 0 || impact.deliveries > 0)))

  const label = (en: string, zh: string) => chinese ? zh : en
  const size = (bytes: number | null) => {
    if (bytes == null) return '—'
    if (bytes < 1024) return `${bytes} B`
    if (bytes < 1048576) return `${(bytes / 1024).toFixed(1)} KiB`
    return `${(bytes / 1048576).toFixed(2)} MiB`
  }

  function clearPolicy() {
    status = undefined
    policy = undefined
    impact = undefined
  }

  function toggle() {
    open = !open
    if (!open) {
      generation++
      token = ''
      clearPolicy()
      devices = undefined
      revoke = undefined
      busy = false
      message = ''
    }
  }

  async function request<T>(action: Record<string, unknown>, accept: (value: T) => void) {
    if (busy) return
    const current = generation
    busy = true
    message = ''
    try {
      const value = await invoke<T>('manage_relay', { relay, admin: token, action })
      if (current === generation) accept(value)
    } catch (error) {
      if (current !== generation) return
      const failure = error && typeof error === 'object' ? error as ManagementError : undefined
      switch (failure?.status) {
        case 409:
          clearPolicy()
          message = label('Another client changed the Relay policy. Read settings again and review a new preview.', '另一客户端已修改 Relay 策略。请重新读取设置并预览清理。')
          break
        case 428:
          impact = undefined
          message = label('The cleanup selection changed. Preview it again before applying.', '清理范围已变化。请重新预览后再应用。')
          break
        case 401:
          clearPolicy()
          devices = undefined
          revoke = undefined
          message = label('Relay refused the management token.', 'Relay 拒绝了管理令牌。')
          break
        default:
          if (action.operation === 'save') impact = undefined
          message = failure?.message ?? String(error)
      }
    } finally {
      if (current === generation) busy = false
    }
  }

  function load() {
    void request<Status>({ operation: 'read' }, value => {
      status = value
      policy = { ...value.policy }
      impact = undefined
    })
  }

  function change(apply: boolean) {
    if (busy || !status || !policy || (apply && !impact)) return
    const payload = {
      expected_revision: status.revision,
      policy: { ...policy },
      confirm_cleanup: apply && cleanupNeeded,
    }
    if (!apply) {
      impact = undefined
      void request<Impact>({ operation: 'preview', payload }, value => { impact = value })
      return
    }
    void request<Pick<Status, 'revision' | 'policy'>>({ operation: 'save', payload }, value => {
      if (status) status = { ...status, ...value }
      policy = { ...value.policy }
      impact = undefined
      message = label('Policy saved', '留存策略已保存')
    })
  }

  function listDevices() {
    void request<Device[]>({ operation: 'devices' }, value => { devices = value })
  }
</script>

<section class="surface settings">
  <button type="button" class="invite-disclosure" aria-expanded={open} aria-controls="relay-management" onclick={toggle}>
    {label('Manage Relay', 'Relay 管理')}<span aria-hidden="true">{open ? '▾' : '›'}</span>
  </button>
  <div id="relay-management" class="invite-body" hidden={!open}>
    {#if open}
      <label>{label('Management token', '管理令牌')}
        <input type="password" autocomplete="off" bind:value={token} disabled={busy}
          oninput={() => { clearPolicy(); devices = undefined; revoke = undefined }} />
      </label>
      <div class="form-actions">
        <button type="button" class="secondary" disabled={busy || !token.trim()} onclick={load}>{label('Read Relay settings', '读取服务器设置')}</button>
        <button type="button" class="secondary" disabled={busy || !token.trim()} onclick={listDevices}>{label('List enrolled devices', '查看已接入设备')}</button>
      </div>
      {#if status && policy}
        <p>{label('Revision', '配置版本')} {status.revision} · SQLite {size(status.database_bytes)} · WAL {size(status.wal_bytes)}</p>
        <p>{label('Event payload', '事件数据')} {size(status.event_bytes)} · {label('Pending / failed push', '推送待发／失败')} {status.pending_deliveries} / {status.failed_deliveries}</p>
        <div class="policy-fields">
          <label>{label('Reply storage', '保存正文')}
            <select aria-label={label('Reply storage', '保存正文')} bind:value={policy.body_mode} disabled={busy} onchange={() => impact = undefined}>
              <option value="full">{label('Full reply', '全文')}</option>
              <option value="summary">{label('240-character summary', '240 字符摘要')}</option>
              <option value="metadata">{label('Metadata', '仅元数据')}</option>
            </select>
          </label>
          {#each fields as field}
            <label>{label(field.en, field.zh)}
              <input type="number" min={field.min} max={field.max} step="1" placeholder={label('No configured limit', '未设上限')}
                bind:value={policy[field.key]} disabled={busy} oninput={() => impact = undefined} />
            </label>
          {/each}
        </div>
        <div class="form-actions">
          <button type="button" class="secondary" disabled={busy} onclick={() => change(false)}>{label('Preview cleanup', '预览清理')}</button>
        </div>
        {#if impact}
          <p>{label('Events / push records selected for deletion', '将清理的事件／推送记录')} {impact.events} / {impact.deliveries} · {size(impact.event_bytes)}</p>
          <div class="form-actions">
            <button type="button" class="primary" disabled={busy} onclick={() => change(true)}>
              {cleanupNeeded ? label('Apply policy and authorize cleanup', '应用策略并确认清理') : label('Apply policy', '应用策略')}
            </button>
          </div>
        {/if}
      {/if}
      {#if devices}
        {#each devices as device (device.id)}
          <div>
            <p>{device.name} · {device.role} · {new Date(device.expires_at_ms).toLocaleDateString()}</p>
            {#if revoke === device.id}
              <button type="button" class="secondary" disabled={busy} onclick={() => request({ operation: 'revoke', id: device.id }, () => {
                devices = devices?.filter(item => item.id !== device.id); revoke = undefined
              })}>{label('Confirm revoke', '确认撤销')}</button>
              <button type="button" class="secondary" onclick={() => revoke = undefined}>{label('Cancel', '取消')}</button>
            {:else}
              <button type="button" class="secondary" disabled={busy} onclick={() => revoke = device.id}>{label('Revoke device', '撤销设备')}</button>
            {/if}
          </div>
        {:else}
          <p>{label('No enrolled devices', '没有已接入设备')}</p>
        {/each}
      {/if}
      {#if message}<p role="status">{message}</p>{/if}
    {/if}
  </div>
</section>

<style>
  .policy-fields {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 260px), 1fr));
    gap: 12px 16px;
  }
</style>
