<script lang="ts">
  import { onMount } from 'svelte'
  import { bridge, type CodexHookOperation, type CodexHookProfile } from './bridge'

  let { chinese }: { chinese: boolean } = $props()
  const text = (zh: string, en: string) => chinese ? zh : en
  let current = $state<CodexHookProfile>()
  let preview = $state<CodexHookProfile>()
  let readMetadata = $state(false)
  let busy = $state(false)
  let error = $state('')
  let message = $state('')
  const installed = $derived(current?.bindings.filter(binding => binding.installed).length ?? 0)
  const paused = $derived(current?.bindings.some(binding => binding.paused) ?? false)
  const matching = $derived(current?.bindings.filter(binding => binding.matches_profile).length ?? 0)
  const available = $derived(Boolean(current?.default_session_directory_exists || current?.opted_in_session_directory))

  async function change(operation: CodexHookOperation) {
    if (busy) return
    busy = true
    error = ''
    message = ''
    try {
      const result = await bridge.codexSharedHooks(operation, operation === 'install' ? readMetadata : undefined)
      if (operation === 'preview') {
        preview = result
        readMetadata = Boolean(result.opted_in_session_directory)
        return
      }
      current = result
      preview = undefined
      if (operation === 'install') message = text('已写入共享 Hook。请在 Codex 中完成原生审核。', 'Shared hooks were written. Review them in Codex.')
      if (operation === 'pause') message = text('已暂停共享生命周期 Hook。', 'Shared lifecycle hooks are paused.')
      if (operation === 'resume') message = text('已恢复共享生命周期 Hook。', 'Shared lifecycle hooks are active.')
      if (operation === 'remove') message = text('已移除这组生命周期 Hook。', 'Lifecycle hooks were removed.')
    } catch (cause) {
      error = String(cause)
    } finally {
      busy = false
    }
  }

  onMount(() => { void change('status') })
</script>

<section class="surface codex-hooks" aria-label={text('Codex 生命周期 Hook', 'Codex lifecycle hooks')}>
  <div class="section-title">
    <h2>{text('Codex 生命周期 Hook', 'Codex lifecycle hooks')}</h2>
    <button type="button" class="subtle" onclick={() => change('status')} disabled={busy}>{text('读取状态', 'Read status')}</button>
  </div>
  {#if error}<p class="feedback error" role="alert">{error}</p>{/if}
  {#if current}
    <div class="summary-line">
      <p>{text('Desktop 与 CLI 共享用户级配置。', 'Desktop and CLI share the user-level configuration.')} <code>{current.path}</code></p>
      <small>{text(`${matching}/${current.bindings.length} 项符合共享配置`, `${matching}/${current.bindings.length} match the shared configuration`)}{paused ? text(' · 已暂停', ' · Paused') : ''}</small>
    </div>
    {#if current.legacy_completion_hook}<p class="muted">{text('旧版完成通知 Hook 在下方单独管理。', 'Manage the legacy completion hook separately below.')}</p>{/if}
    <div class="actions">
      <button type="button" class="secondary" onclick={() => change('preview')} disabled={busy}>{text('预览共享 Hook', 'Preview shared hooks')}</button>
      <button type="button" class="secondary" onclick={() => change(paused ? 'resume' : 'pause')} disabled={busy || !matching}>{paused ? text('恢复共享 Hook', 'Resume shared hooks') : text('暂停共享 Hook', 'Pause shared hooks')}</button>
      <button type="button" class="secondary" onclick={() => change('remove')} disabled={busy || !installed}>{text('移除生命周期 Hook', 'Remove lifecycle hooks')}</button>
    </div>
    {#if message}<p class="feedback" role="status">{message}</p>{/if}
    {#if preview}
      <div class="shared-preview" aria-label={text('共享 Hook 预览', 'Shared hook preview')}>
        <label class="session-opt-in">
          <input type="checkbox" bind:checked={readMetadata} disabled={busy || !available} />
          <span>{text('读取 Hook 指定会话的来源和终态', 'Read origin and terminal metadata from the session referenced by the hook')}</span>
        </label>
        {#if readMetadata || !available}<code>{current.opted_in_session_directory ?? current.default_session_directory}</code>{/if}
        {#if !available}<small>{text('会话目录尚未创建。', 'The session directory does not exist yet.')}</small>{/if}
        <ul>
          {#each preview.bindings as binding (binding.event)}
            <li><code>{binding.event}</code> <small>{binding.title}</small></li>
          {/each}
        </ul>
        <div class="actions">
          <button type="button" class="primary" onclick={() => change('install')} disabled={busy}>{text('写入共享 Hook', 'Write shared hooks')}</button>
          <button type="button" class="subtle" onclick={() => preview = undefined} disabled={busy}>{text('取消', 'Cancel')}</button>
        </div>
      </div>
    {/if}
  {/if}
</section>

<style>
  .codex-hooks { padding: 10px 12px; margin-bottom: 10px; display: grid; gap: 8px; }
  .codex-hooks .section-title { padding: 0; border: 0; }
  .codex-hooks .summary-line p, .muted, .feedback { margin: 0; }
  .summary-line, .actions { display: flex; flex-wrap: wrap; align-items: center; gap: 7px 12px; }
  .summary-line { justify-content: space-between; font-size: 12px; }
  .shared-preview { border-top: 1px solid var(--line); padding-top: 7px; display: grid; gap: 7px; }
  .session-opt-in { display: flex; align-items: center; gap: 7px; }
  .shared-preview ul { list-style: none; display: grid; grid-template-columns: repeat(auto-fit, minmax(173px, 1fr)); gap: 4px 8px; margin: 0; padding: 0; }
  .shared-preview li { display: grid; }
  input[type='checkbox'] { accent-color: var(--accent); }
</style>
