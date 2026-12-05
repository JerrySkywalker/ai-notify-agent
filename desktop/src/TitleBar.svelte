<script lang="ts">
  import { onMount } from 'svelte'
  import type { Snippet } from 'svelte'
  import { getCurrentWindow } from '@tauri-apps/api/window'
  import type { Text } from './i18n'

  let { t, active, sidebarToggle }: {
    t: Text
    active: boolean
    sidebarToggle?: Snippet
  } = $props()
  let maximized = $state(false)
  let snapHovered = $state(false)
  let failure = $state('')
  const appWindow = $derived(active ? getCurrentWindow() : undefined)

  onMount(() => {
    const current = appWindow
    if (!current) return
    const refresh = async () => { maximized = await current.isMaximized() }
    let disposed = false
    const cleanup: (() => void)[] = []
    const keep = (stop: () => void) => { if (disposed) stop(); else cleanup.push(stop) }
    void current.onResized(() => void refresh().catch(report)).then(keep).then(refresh).catch(report)
    void current.listen<boolean>('ainotify:caption-hover', ({ payload }) => { snapHovered = payload }).then(keep).catch(report)
    return () => { disposed = true; cleanup.forEach((stop) => stop()) }
  })

  function report(error: unknown) { failure = String(error) }
  async function operate(action: 'minimize' | 'toggleMaximize' | 'close') {
    failure = ''
    try { await appWindow?.[action]() }
    catch (error) { report(error) }
  }
</script>

<header class="titlebar">
  <div class="titlebar-rail" class:has-sidebar={sidebarToggle !== undefined} data-tauri-drag-region>
    {#if sidebarToggle}
      {@render sidebarToggle()}
    {:else}
      <div class="titlebar-brand">
        <span class="brand-icon" aria-hidden="true"></span><strong>AINotify</strong>
      </div>
    {/if}
  </div>
  <div class="titlebar-drag" data-tauri-drag-region>
    {#if failure}<span role="alert" title={failure}>{t.windowError}</span>{/if}
  </div>
  {#if active}
    <div class="window-actions">
      <button class="window-action" type="button" aria-label={t.minimize} title={t.minimize} onclick={() => operate('minimize')}>
        <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M3 8.5h10" /></svg>
      </button>
      <button class="window-action" class:snap-hover={snapHovered} type="button" aria-label={maximized ? t.restore : t.maximize} title={maximized ? t.restore : t.maximize} onclick={() => operate('toggleMaximize')}>
        <svg viewBox="0 0 16 16" aria-hidden="true">
          {#if maximized}<path d="M5.5 2.5h8v8m-11-5h8v8h-8z" />{:else}<path d="M3.5 3.5h9v9h-9z" />{/if}
        </svg>
      </button>
      <button class="window-action window-close" type="button" aria-label={t.closeWindow} title={t.closeWindow} onclick={() => operate('close')}>
        <svg viewBox="0 0 16 16" aria-hidden="true"><path d="m3.5 3.5 9 9m0-9-9 9" /></svg>
      </button>
    </div>
  {/if}
</header>
