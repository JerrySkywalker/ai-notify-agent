<script lang="ts">
  import { onMount } from 'svelte'
  import { bridge, native, type Appearance, type Delivery, type HookStatus, type Page, type Snapshot } from './bridge'
  import { en, zh } from './i18n'
  import TitleBar from './TitleBar.svelte'
  import RelayManagement from './RelayManagement.svelte'
  import TraceWorkbench from './TraceWorkbench.svelte'
  import { readTraceView, saveTraceView } from './trace-view'
  import CaptureSources from './CaptureSources.svelte'
  import CodexHooks from './CodexHooks.svelte'
  import { toDataURL } from 'qrcode'

  const params = new URLSearchParams(window.location.search)
  const tray = params.has('tray')
  const detachedTrace = params.has('trace')
  const windowsChrome = native && navigator.userAgent.includes('Windows')
  const pages: { name: Page; icon: string }[] = [
    { name: 'activity', icon: 'activity' }, { name: 'trace', icon: 'trace' },
    { name: 'sources', icon: 'sources' }, { name: 'hooks', icon: 'hooks' },
    { name: 'connection', icon: 'connection' }, { name: 'appearance', icon: 'appearance' },
  ]
  let page = $state<Page>('activity')
  let sidebarCollapsed = $state(localStorage.getItem('ainotify.sidebar.collapsed') === 'true')
  let data = $state<Snapshot>()
  let appearance = $state<Appearance>({ language: 0, theme: 0, accent: 0 })
  let savingAppearance = $state(false)
  let systemDark = $state(false)
  let chinese = $derived(appearance.language === 2 || (appearance.language === 0 && navigator.language.toLowerCase().startsWith('zh')))
  let t = $derived(chinese ? zh : en)
  let theme = $derived(['light', 'light', 'graphite', 'black'][appearance.theme === 0 && systemDark ? 2 : appearance.theme])
  let accent = $derived(['jade', 'blue', 'violet'][appearance.accent])
  let hooks = $state<HookStatus[]>([])
  let busy = $state('')
  let feedback = $state<{ text: string; detail?: string; error?: boolean }>()
  let loadError = $state('')
  let name = $state('')
  let url = $state('')
  let token = $state('')
  let inviteExpanded = $state(false)
  let enrollAdmin = $state('')
  let grantInbox = $state(false)
  let invitation = $state<{ image: string; expires: number }>()
  let inviteRequest = 0
  let inviteTimer: number | undefined
  let forward = $state(false)
  let summaryOnly = $state(false)
  let autostart = $state(false)
  let verification = $state<{ device_id: string; checked_at_ms: number }>()
  let selectedEvent = $state<Delivery>()
  let detailTraceError = $state('')
  let locatingTrace = $state(false)
  let detail = $derived(data?.activity.find((item) => item.id === selectedEvent?.id) ?? selectedEvent)
  let dialog = $state<HTMLDialogElement>()
  let pending = $derived(data?.status.pending ?? 0)
  let ready = $derived(Boolean(data?.connection))
  let edited = $derived(!data?.connection ||
    name !== data.connection.device_name || url !== data.connection.relay ||
    forward !== data.connection.include_message ||
    (forward && summaryOnly) !== data.connection.summary_only || Boolean(token.trim()))
  let verified = $derived(Boolean(verification) && !edited)
  let booting = true
  let refreshing = false

  $effect(() => { document.documentElement.lang = chinese ? 'zh-CN' : 'en' })
  $effect(() => { document.documentElement.dataset.theme = theme; document.documentElement.dataset.accent = accent })
  $effect(() => { if (!tray && !detachedTrace) localStorage.setItem('ainotify.sidebar.collapsed', String(sidebarCollapsed)) })

  function time(milliseconds: number | null | undefined, date = false) {
    if (milliseconds == null) return '—'
    const options: Intl.DateTimeFormatOptions = { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false }
    if (date) { options.month = 'short'; options.day = 'numeric' }
    return new Intl.DateTimeFormat(chinese ? 'zh-CN' : 'en-US', options).format(milliseconds)
  }

  const toolName = (key: string) => ({ codex: 'Codex', 'claude-code': 'Claude Code', 'cursor-ide': t.grokCompat, 'grok-build': 'Grok Build Terminal', 'agy-cli': 'Antigravity CLI (agy)', 'copilot-cli': 'GitHub Copilot CLI', opencode: 'OpenCode', manual: t.testEvent }[key] ?? key)
  const hookInitial = (key: string) => ({ codex: 'C', 'cursor-ide': 'G', 'grok-build': 'G', 'agy-cli': 'A', opencode: 'O' }[key] ?? '?')
  const hookHelp = (key: string) => ({ codex: t.codexAuth, opencode: t.openCodeHelp, 'cursor-ide': t.grokCompatHelp, 'grok-build': t.grokTerminalHelp, 'agy-cli': t.agyHelp }[key] ?? t.authorization)
  const eventName = (event: Delivery) => event.frontend?.label ?? toolName(event.tool)
  const deliveryLabel = (state: Delivery['state']) =>
    state === 'acknowledged' ? t.acknowledged : state === 'rejected' ? t.rejected : t.waiting
  const errorMessage = (error: unknown) => String(error instanceof Error ? error.message : error)

  async function update() {
    if (refreshing) return
    refreshing = true
    try {
      const snapshot = await bridge.snapshot()
      if (data?.connection?.relay !== snapshot.connection?.relay) setInviteExpanded(false)
      data = snapshot
      loadError = ''
      if (booting || tray || detachedTrace) appearance = snapshot.appearance
      if (detachedTrace) {
        booting = false
        return
      }
      if (booting) {
        name = snapshot.connection?.device_name ?? ''
        url = snapshot.connection?.relay ?? ''
        forward = snapshot.connection?.include_message ?? false
        summaryOnly = snapshot.connection?.summary_only ?? false
        if (native) {
          try { autostart = await bridge.autostartStatus() } catch { autostart = false }
        }
        const destination = await bridge.destination()
        const hash = !native ? window.location.hash.slice(1) : ''
        const selected = pages.find(({ name }) => name === hash)?.name
        page = destination ?? selected ?? (snapshot.connection ? 'activity' : 'connection')
        if (page === 'hooks') hooks = await bridge.hookStatus()
        booting = false
      }
    } catch (error) {
      loadError = errorMessage(error)
    } finally {
      refreshing = false
    }
  }

  onMount(() => {
    const scheme = window.matchMedia('(prefers-color-scheme: dark)')
    systemDark = scheme.matches
    const setScheme = () => { systemDark = scheme.matches }
    scheme.addEventListener('change', setScheme)
    void update()
    const poll = window.setInterval(update, 2500)
    let disposed = false
    let unlisten: (() => void) | undefined
    if (!tray && !detachedTrace) void bridge.onNavigate(async () => {
      const destination = await bridge.destination()
      if (destination) await go(destination)
    }).then((stop) => { if (disposed) stop(); else unlisten = stop }).catch((error) => { loadError = errorMessage(error) })
    return () => {
      disposed = true
      unlisten?.()
      window.clearInterval(poll)
      window.clearTimeout(inviteTimer)
      scheme.removeEventListener('change', setScheme)
    }
  })

  async function go(target: Page) {
    if (tray) return bridge.navigate(target)
    page = target
    setInviteExpanded(false)
    feedback = undefined
    if (target === 'hooks') await refreshHooks()
  }

  function clearInvitation() {
    window.clearTimeout(inviteTimer)
    invitation = undefined
  }

  function setInviteExpanded(open: boolean) {
    inviteExpanded = open
    if (!open) {
      inviteRequest++
      enrollAdmin = ''
      grantInbox = false
      clearInvitation()
    }
  }

  async function invitePhone() {
    const saved = data?.connection
    const admin = enrollAdmin.trim()
    if (!inviteExpanded || !saved || edited || busy || !admin) return
    const request = ++inviteRequest
    busy = 'invite'
    clearInvitation()
    enrollAdmin = ''
    try {
      const issued = await bridge.createPhoneInvitation(saved.relay, admin, grantInbox)
      if (request !== inviteRequest) return
      const code = 'ainotify-enroll:v1?' + new URLSearchParams({ relay: saved.relay, code: issued.code }).toString()
      const image = await toDataURL(code, { scale: 6, margin: 4, errorCorrectionLevel: 'Q' })
      if (request === inviteRequest && issued.expires_at_ms > Date.now()) {
        invitation = { image, expires: issued.expires_at_ms }
        inviteTimer = window.setTimeout(clearInvitation, issued.expires_at_ms - Date.now())
      }
    } catch (error) {
      if (request === inviteRequest) feedback = { text: t.inviteFailed, detail: errorMessage(error), error: true }
    } finally { busy = '' }
  }

  async function refreshHooks() {
    try { hooks = await bridge.hookStatus() }
    catch (error) { feedback = { text: t.unreadable, detail: errorMessage(error), error: true } }
  }

  async function changeHook(key: string, action: 'install' | 'remove') {
    busy = key
    try {
      await bridge.changeHook(key, action)
      feedback = { text: action === 'install' ? t.hookInstalled : t.hookRemoved, detail: toolName(key) }
      await refreshHooks()
    } catch (error) {
      feedback = { text: t.hookError, detail: errorMessage(error), error: true }
    } finally { busy = '' }
  }

  async function save() {
    busy = 'save'
    verification = undefined
    try {
      const saved = await bridge.saveConnection({ device_name: name, relay: url, include_message: forward, summary_only: forward && summaryOnly, token })
      setInviteExpanded(false)
      name = saved.device_name
      url = saved.relay
      token = ''
      feedback = { text: t.saved }
      await update()
    } catch (error) {
      feedback = { text: t.failed, detail: errorMessage(error), error: true }
    } finally { busy = '' }
  }

  async function check() {
    busy = 'check'
    try {
      verification = await bridge.checkConnection()
      feedback = { text: t.verified }
    } catch (error) {
      verification = undefined
      feedback = { text: t.failed, detail: errorMessage(error), error: true }
    } finally { busy = '' }
  }

  async function toggleAutostart(enabled: boolean) {
    const previous = autostart
    autostart = enabled
    busy = 'autostart'
    try {
      autostart = await bridge.setAutostart(enabled)
      feedback = { text: autostart ? t.autostartOn : t.autostartOff }
    } catch (error) {
      autostart = previous
      feedback = { text: t.autostartFailed, detail: errorMessage(error), error: true }
    } finally { busy = '' }
  }

  async function changeAppearance(key: keyof Appearance, value: number) {
    if (savingAppearance) return
    savingAppearance = true
    const previous = $state.snapshot(appearance)
    appearance = { ...appearance, [key]: value }
    try { await bridge.saveAppearance($state.snapshot(appearance)); feedback = undefined }
    catch (error) {
      appearance = previous
      feedback = { text: t.failed, detail: errorMessage(error), error: true }
    } finally { savingAppearance = false }
  }

  async function sendTest() {
    if (!ready) { await go('connection'); return }
    busy = 'send'
    try {
      await bridge.sendTest()
      feedback = { text: t.testQueued }
      await update()
    } catch (error) {
      feedback = { text: t.failed, detail: errorMessage(error), error: true }
    } finally { busy = '' }
  }

  function showDetail(event: Delivery) {
    selectedEvent = event
    detailTraceError = ''
    dialog?.showModal()
  }

  async function showDeliveryTrace(event: Delivery) {
    if (!event.session_id) return
    locatingTrace = true
    detailTraceError = ''
    try {
      const scope = { client_id: event.frontend?.id ?? event.tool, session_id: event.session_id }
      const end = await bridge.traceTurnAnchor(scope, event.turn_id ?? null, event.id)
      if (selectedEvent?.id !== event.id || !dialog?.open) return
      if (end == null) {
        detailTraceError = chinese ? '还没有这轮执行的本机轨迹。' : 'No local trace is available for this turn.'
        return
      }
      const view = readTraceView()
      saveTraceView({ ...view, scope, end, group: '', remembered: { ...view.remembered, [scope.client_id]: scope.session_id } })
      dialog.close()
      await go('trace')
    } catch (error) {
      if (selectedEvent?.id === event.id) detailTraceError = errorMessage(error)
    } finally {
      locatingTrace = false
    }
  }
</script>

<svelte:window onkeydown={(event) => { if (tray && event.key === 'Escape') void bridge.closeTray() }} />

{#snippet sidebarToggle()}
  <button type="button" class="subtle sidebar-toggle" aria-expanded={!sidebarCollapsed} aria-controls="main-navigation"
    aria-label={sidebarCollapsed ? t.expandSidebar : t.collapseSidebar}
    title={sidebarCollapsed ? t.expandSidebar : t.collapseSidebar}
    onclick={() => sidebarCollapsed = !sidebarCollapsed}>
    <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M10 4 6 8l4 4" /></svg>
  </button>
{/snippet}

{#if tray}
  <div class="tray-panel">
    <div class="tray-brand"><span class="brand-icon"></span><div><strong>AINotify</strong><small>{data?.connection?.device_name ?? t.localDevice}</small></div></div>
    <div class="tray-status" class:warn={pending > 0 || !ready}>
      <span class="dot"></span>
      <strong>{ready ? pending > 0 ? `${pending} ${t.pending}` : t.configured : t.unconfigured}</strong>
      {#if ready && !pending && data?.status.last_sent_ms}<small>{time(data.status.last_sent_ms)}</small>{/if}
    </div>
    {#if feedback}<p role="status" class="tray-feedback">{feedback.text}</p>{/if}
    <div class="tray-actions">
      <button onclick={() => go('activity')}>{t.showActivity}<span aria-hidden="true">↗</span></button>
      <button onclick={() => go('connection')}>{t.settings}<span aria-hidden="true">↗</span></button>
      <button onclick={sendTest} disabled={busy === 'send'}>{t.sendTest}<span aria-hidden="true">↗</span></button>
      <button onclick={() => bridge.quit()}>{t.quit}</button>
    </div>
  </div>
{:else if detachedTrace}
  <div class="layout detached-trace">
    {#if windowsChrome || !native}<TitleBar t={t} active={windowsChrome} />{/if}
    <main class="trace-page">
      <div class="heading"><h1>{t.trace}</h1></div>
      {#if loadError}<div class="feedback error" role="alert">{loadError}</div>{/if}
      <TraceWorkbench {chinese} detached />
    </main>
  </div>
{:else}
  <div class="layout" class:sidebar-collapsed={sidebarCollapsed}>
    {#if windowsChrome || !native}<TitleBar t={t} active={windowsChrome} {sidebarToggle} />{/if}
    <aside class="sidebar" id="main-sidebar">
      {#if native && !windowsChrome}{@render sidebarToggle()}{/if}
      <nav id="main-navigation" aria-label={t.settings}>
        {#each pages as item}
          <button aria-current={page === item.name ? 'page' : undefined} aria-label={t[item.name]} title={t[item.name]} onclick={() => go(item.name)}>
            <span class="nav-icon-slot" aria-hidden="true"><span class="nav-icon {item.icon}"></span></span>
            <span class="nav-label" aria-hidden="true">{t[item.name]}</span>
          </button>
        {/each}
      </nav>
      <div class="sidebar-footer">
        <span class="dot" class:warn={!ready || Boolean(data?.status.last_error)}></span>
        <div class="sidebar-footer-text">
          <strong>{data?.connection?.device_name ?? t.localDevice}</strong>
          <small>{verified ? t.connectionVerified : ready ? t.configured : t.unconfigured}</small>
        </div>
      </div>
    </aside>

    <main class:trace-page={page === 'trace'} class:sources-page={page === 'sources'}>
      <div class="heading">
        <div><h1>{t[page]}</h1><p>{t[`${page}Intro`]}</p></div>
        {#if page === 'activity'}
          <button class="primary" onclick={sendTest} disabled={busy === 'send'}><span aria-hidden="true">↗</span>{ready ? t.sendTest : t.openConnection}</button>
        {:else if page === 'hooks'}
          <div class="hook-heading-actions">
            <button class="secondary" onclick={() => go('sources')}>{t.sources}</button>
            <button class="secondary" onclick={refreshHooks}><span aria-hidden="true">↻</span>{t.refreshHooks}</button>
          </div>
        {/if}
      </div>

      {#if !native}<div class="preview-note">{t.browserPreview}</div>{/if}
      {#if loadError}<div class="feedback error" role="alert">{loadError}</div>{/if}
      {#if feedback}
        <div class="feedback" class:error={feedback.error} role="status"><strong>{feedback.text}</strong>{#if feedback.detail}<span>{feedback.detail}</span>{/if}</div>
      {/if}

      {#if !data && !loadError}
        <p class="muted">{t.loading}</p>
      {:else if page === 'activity'}
        {#if data?.capture_error}<div class="feedback error" role="alert">{t.captureError}</div>{/if}
        {#if !ready}<button class="connection-notice" onclick={() => go('connection')}>{t.needsRelay}<span aria-hidden="true">↗</span></button>{/if}
        <div class="summary">
          <div class:warn={pending > 0}><span>{t.pending}</span><strong>{pending}</strong></div>
          <div class:warn={Boolean(data?.status.rejected)}><span>{t.rejectedCount}</span><strong>{data?.status.rejected ?? 0}</strong></div>
          <div><span>{t.lastConfirmed}</span><strong class:unconfirmed={!data?.status.last_sent_ms}>{data?.status.last_sent_ms ? time(data.status.last_sent_ms, true) : t.noConfirmation}</strong></div>
        </div>
        {#if pending && data?.status.last_error}<div class="feedback error" role="status"><strong>{t.confirmWait}</strong><span>{data.status.last_error}</span></div>{/if}
        <section class="events surface" aria-label={t.recent}>
          <div class="section-title"><h2>{t.recent}</h2><button class="subtle" onclick={update} aria-label={t.refresh} title={t.refresh}>↻</button></div>
          {#if data?.activity.length}
            {#each data.activity as item (item.id)}
              <button class="event-row" onclick={() => showDetail(item)} aria-label={`${t.openEvent}: ${eventName(item)}`}>
                <span class="event-icon">{item.tool === 'manual' ? '↗' : '✓'}</span>
                <span class="event-text"><strong>{eventName(item)}</strong><small>{item.tool === 'manual' ? t.testEvent : t.completed}</small></span>
                <span class="event-status" class:warn={item.state === 'queued'} class:rejected={item.state === 'rejected'}><span class="dot"></span>{deliveryLabel(item.state)}</span>
                <span class="event-time">{time(item.occurred_at_ms)}</span><span aria-hidden="true" class="chevron">›</span>
              </button>
            {/each}
          {:else}
            <div class="empty"><strong>{t.noEvents}</strong><p>{t.empty}</p></div>
          {/if}
        </section>
      {:else if page === 'trace'}
        <TraceWorkbench {chinese} />
      {:else if page === 'sources'}
        <CaptureSources {chinese} openHooks={() => go('hooks')} />
      {:else if page === 'hooks'}
        {#if native}<CodexHooks {chinese} />{/if}
        <section class="surface hook-list">
          <div class="section-title"><h2>{t.hookTitle}</h2></div>
          {#each hooks as hook (hook.tool)}
            {@const recent = data?.activity.find((item) => item.tool === hook.tool)}
            <div class="hook-row">
              <div class="hook-id"><div class="event-icon">{hookInitial(hook.tool)}</div>
                <div><h3>{toolName(hook.tool)}</h3><p>{t.lastTrigger} · {recent ? time(recent.occurred_at_ms, true) : t.noTrigger}</p></div>
              </div>
              <div class="hook-actions">
                <span class="pill" class:installed={hook.installed} class:problem={Boolean(hook.error)}>{hook.installed ? t.installed : hook.error ? t.unreadable : t.absent}</span>
                {#if (hook.tool === 'grok-build' || hook.tool === 'cursor-ide') && hook.installed}
                  <button class="secondary" disabled={busy === hook.tool} onclick={() => changeHook(hook.tool, 'install')}>{t.updateHooks}</button>
                {/if}
                {#if hook.installed !== null}
                  <button class={hook.installed ? 'secondary' : 'primary'} disabled={busy === hook.tool} onclick={() => changeHook(hook.tool, hook.installed ? 'remove' : 'install')}>{hook.installed ? t.remove : t.install}</button>
                {/if}
              </div>
              <div class="hook-meta">
                {#if hook.path}<code>{hook.path}</code>{/if}
                {#if hook.error}<p class="hook-problem">{hook.error}</p>{:else if hook.installed}<p>{hookHelp(hook.tool)}</p>{/if}
              </div>
            </div>
          {/each}
          <div class="hook-row">
            <div class="hook-id"><div class="event-icon">C</div><div><h3>GitHub Copilot CLI</h3><p>{t.copilotProject}</p></div></div>
            <div class="hook-meta"><code>ai-notify-agent --home &lt;collector-dir&gt; hooks install copilot-cli</code><p>{t.copilotHookHelp}</p></div>
          </div>
        </section>
      {:else if page === 'connection'}
        <form class="surface settings" onsubmit={(event) => { event.preventDefault(); void save() }}>
          <div class="section-title"><h2>{t.relayTitle}</h2><span class="pill" class:installed={verified}>{verified ? t.connectionVerified : ready ? t.configured : t.unconfigured}</span></div>
          <label>{t.device}<input required bind:value={name} autocomplete="off" /></label>
          <label>{t.relay}<input required bind:value={url} type="url" autocomplete="off" placeholder="https://relay.example.org" /></label>
          <label>{t.token}<input bind:value={token} type="password" autocomplete="new-password" placeholder={ready ? t.storedToken : t.tokenHint} /></label>
          <label class="toggle"><input type="checkbox" bind:checked={forward} /><span><strong>{t.forward}</strong><small>{t.forwardHelp}</small></span></label>
          {#if forward}
            <label class="toggle"><input type="checkbox" bind:checked={summaryOnly} /><span>{t.summaryOnly}</span></label>
          {/if}
          {#if native}
            <label class="toggle"><input type="checkbox" checked={autostart} disabled={busy === 'autostart'} onchange={(event) => void toggleAutostart(event.currentTarget.checked)} /><span><strong>{t.autostart}</strong><small>{t.autostartHelp}</small></span></label>
          {/if}
          <div class="form-actions"><button class="primary" type="submit" disabled={Boolean(busy)}>{t.save}</button><button class="secondary" type="button" onclick={check} disabled={edited || Boolean(busy)}>{busy === 'check' ? t.checking : t.check}</button></div>
          {#if verification && !edited}
            <div class="connection-next">
              <p class="verified">{t.deviceId} <code>{verification.device_id}</code> · {time(verification.checked_at_ms, true)}</p>
              <div class="form-actions"><button class="secondary" type="button" onclick={() => go('hooks')}>{t.manageHooks}</button><button class="secondary" type="button" onclick={() => go('activity')}>{t.showActivity}</button></div>
            </div>
          {/if}
        </form>
        {#if native && ready}
          {#if data?.connection}
            {#key data.connection.relay}
              <RelayManagement relay={data.connection.relay} {chinese} />
            {/key}
          {/if}
          <section class="surface settings">
            <button class="invite-disclosure" type="button" aria-expanded={inviteExpanded} aria-controls="phone-invite" onclick={() => setInviteExpanded(!inviteExpanded)}>
              {t.phoneInvite}<span aria-hidden="true">{inviteExpanded ? '▾' : '›'}</span>
            </button>
            <div id="phone-invite" class="invite-body" hidden={!inviteExpanded}>
              {#if inviteExpanded}
                <label>{t.enrollToken}<input type="password" bind:value={enrollAdmin} autocomplete="off" /></label>
                <label class="toggle"><input type="checkbox" bind:checked={grantInbox} /><span>{t.enrollInbox}</span></label>
                <div class="form-actions"><button class="secondary" type="button" onclick={invitePhone} disabled={edited || Boolean(busy) || !enrollAdmin.trim()}>{t.createInvite}</button></div>
                {#if invitation}
                  <img src={invitation.image} width="224" height="224" alt={t.createInvite} />
                  <p>{t.inviteExpiry} {time(invitation.expires)}</p>
                  <div class="form-actions"><button class="secondary" type="button" onclick={clearInvitation}>{t.hideInvite}</button></div>
                {/if}
              {/if}
            </div>
          </section>
        {/if}
      {:else}
        <div class="appearance-grid">
          <section class="surface options">
            <label>{t.language}<select value={appearance.language} disabled={savingAppearance} onchange={(event) => changeAppearance('language', Number(event.currentTarget.value))}><option value={0}>{t.system}</option><option value={1}>English</option><option value={2}>简体中文</option></select></label>
            <label>{t.theme}<select value={appearance.theme} disabled={savingAppearance} onchange={(event) => changeAppearance('theme', Number(event.currentTarget.value))}><option value={0}>{t.system}</option><option value={1}>{t.light}</option><option value={2}>{t.graphite}</option><option value={3}>{t.black}</option></select></label>
            <div class="accent-row"><strong>{t.accent}</strong><div aria-label={t.accent} class="swatches">
              {#each [t.jade, t.blue, t.violet] as label, index}
                <button class="swatch" aria-pressed={appearance.accent === index} disabled={savingAppearance} onclick={() => changeAppearance('accent', index)}><span class={['jade', 'blue', 'violet'][index]}></span>{label}</button>
              {/each}
            </div></div>
          </section>
          <section class="surface theme-preview">
            <div class="section-title"><h2>{t.preview}</h2></div>
            <span class="pill installed"><span class="dot"></span>{t.acknowledged}</span><p>{t.previewHelp}</p>
          </section>
        </div>
      {/if}
    </main>
  </div>
  <dialog bind:this={dialog} aria-labelledby="event-heading">
    {#if detail}
      <div class="section-title"><h2 id="event-heading">{eventName(detail)}</h2><button class="subtle" aria-label={t.closeDetails} onclick={() => dialog?.close()}>×</button></div>
      <ol class="delivery-steps" aria-label={t.stage}>
        <li><span class="stage-icon done" aria-hidden="true">✓</span><div><strong>{t.captured}</strong><small>{time(detail.occurred_at_ms, true)}</small></div></li>
        <li><span class="stage-icon done" aria-hidden="true">✓</span><div><strong>{t.queued}</strong>
          {#if detail.silent}<small>{chinese ? '静默同步' : 'Silent sync'}</small>{/if}
        </div></li>
        <li><span class="stage-icon" class:done={detail.state === 'acknowledged'} class:warn={detail.state !== 'acknowledged'} aria-hidden="true">{detail.state === 'acknowledged' ? '✓' : detail.state === 'rejected' ? '!' : '…'}</span><div><strong>{deliveryLabel(detail.state)}</strong>
          {#if detail.acknowledged_at_ms}<small>{time(detail.acknowledged_at_ms, true)}</small>{:else if detail.state === 'queued'}<small>{t.confirmWait}</small>{/if}
          {#if detail.error}<small>{detail.error}</small>{/if}
        </div></li>
      </ol>
      <dl><dt>{t.deliveryId}</dt><dd><code>{detail.id}</code></dd></dl>
      {#if detail.session_id && (detail.turn_id || detail.tool === 'copilot-cli')}
        <button class="secondary" type="button" disabled={locatingTrace} onclick={() => showDeliveryTrace(detail)}>{chinese ? '查看会话轨迹' : 'View session trace'}</button>
      {/if}
      {#if detailTraceError}<p class="feedback error" role="alert">{detailTraceError}</p>{/if}
    {/if}
  </dialog>
{/if}
