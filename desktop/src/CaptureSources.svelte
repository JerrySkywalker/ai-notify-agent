<script lang="ts">
  import { onMount } from 'svelte'
  import { bridge, native, type LifecycleBinding } from './bridge'

  let { chinese }: { chinese: boolean } = $props()
  let bindings = $state<LifecycleBinding[]>([])
  let failure = $state('')

  async function refresh() {
    failure = ''
    try { bindings = await bridge.codexLifecycleStatus() }
    catch (error) { failure = String(error) }
  }

  onMount(() => { void refresh() })
</script>

<section class="surface settings" aria-label={chinese ? 'Codex 原生 Hook' : 'Native Codex hooks'}>
  <div class="section-title">
    <h2>{chinese ? 'Codex 原生 Hook' : 'Native Codex hooks'}</h2>
    <button type="button" class="secondary" onclick={refresh}>{chinese ? '刷新' : 'Refresh'}</button>
  </div>
  {#if failure}<p class="feedback error" role="alert">{failure}</p>{/if}
  {#if !native}
    <p class="muted">{chinese ? '安装版会显示本机 Hook 配置。' : 'The installed app reads the local hook configuration.'}</p>
  {:else}
    <p class="muted">{chinese ? '原生审核与触发记录由 Codex 和会话轨迹提供。' : 'Review hooks in Codex and check recorded activity in Sessions and traces.'}</p>
    {#each bindings as binding (binding.event)}
      <div class="binding-row">
        <span><strong>{binding.title}</strong> <code>{binding.event}</code></span>
        <span class="pill" class:installed={binding.installed}>{binding.installed ? (chinese ? '配置中存在' : 'Configured') : (chinese ? '未配置' : 'Not configured')}</span>
      </div>
    {/each}
  {/if}
</section>

<style>
  .binding-row { display: flex; justify-content: space-between; align-items: center; flex-wrap: wrap; gap: 4px 9px; border-top: 1px solid var(--line); padding-top: 5px; }
  code { color: var(--muted); font-size: .85em; }
</style>
