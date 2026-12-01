import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { createWriteStream, existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { basename, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { setTimeout as delay } from 'node:timers/promises'
import { chromium } from 'playwright-core'

assert.equal(process.platform, 'win32')
process.env.NO_PROXY = [process.env.NO_PROXY, '127.0.0.1', 'localhost'].filter(Boolean).join(',')
const [desktopArgument, relayArgument] = process.argv.slice(2)
assert(desktopArgument && relayArgument, 'pass paths to ainotify-desktop.exe and ai-notify-relay.exe')
const desktopExe = resolve(desktopArgument)
const relayExe = resolve(relayArgument)
const script = fileURLToPath(new URL('window-message.ps1', import.meta.url))
const output = fileURLToPath(new URL('../../build/tauri-acceptance/', import.meta.url))
const scratch = join(output, 'windows-' + new Date().toISOString().replace(/[:.]/g, '-'))
const home = join(scratch, 'state')
const codex = join(scratch, 'codex-config')
const claude = join(scratch, 'claude-config')
const cursor = join(scratch, 'cursor-config')
const opencode = join(scratch, 'opencode-config')
const reader = randomBytes(30).toString('hex')
const writer = randomBytes(30).toString('hex')
const hookFile = join(codex, 'hooks.json')
const otherHook = { type: 'command', command: 'fixture-other-hook' }
const children = []
const checks = []
let connection
let current
let service

for (const directory of [home, codex, claude, cursor, join(opencode, 'plugins')]) mkdirSync(directory, { recursive: true })
writeFileSync(join(home, 'appearance.json'), JSON.stringify({language: 1, theme: 1, accent: 0}))
writeFileSync(hookFile, JSON.stringify({ hooks: { Stop: [{ hooks: [otherHook] }] } }))
writeFileSync(join(claude, 'settings.json'), JSON.stringify({ fixture: true }))
writeFileSync(join(cursor, 'hooks.json'), JSON.stringify({ version: 1, hooks: { afterFileEdit: [{ command: 'fixture-other-hook' }] } }))
writeFileSync(join(opencode, 'plugins', 'other.js'), '// unrelated OpenCode fixture')

async function wait(label, check, deadline = 18_000) {
  const start = Date.now()
  let lastError
  while (Date.now() - start < deadline) {
    try {
      const result = await check()
      if (result) return result
    } catch (error) { lastError = error }
    await delay(200)
  }
  throw new Error('Timed out: ' + label, { cause: lastError })
}

async function port() {
  const listener = createServer()
  await new Promise((done) => listener.listen(0, '127.0.0.1', done))
  const value = listener.address().port
  await new Promise((done) => listener.close(done))
  return value
}

function launch(executable, args, env) {
  const child = spawn(executable, args, { env: { ...process.env, ...env }, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] })
  const log = createWriteStream(join(scratch, basename(executable) + '.log'), { flags: 'a' })
  child.stdout.pipe(log, { end: false })
  child.stderr.pipe(log, { end: false })
  child.once('close', (code) => log.end('exit ' + code + '\n'))
  child.once('error', (error) => log.write(error.message))
  children.push(child)
  return child
}

async function stop(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return
  const exited = new Promise((done) => child.once('exit', done))
  child.kill()
  await exited
}

const relayPort = await port()
let debugPort
let launchNumber = 0
const relayUrl = 'http://127.0.0.1:' + relayPort
const debugUrl = () => 'http://127.0.0.1:' + debugPort
const stateFile = (name) => join(home, name)
const readJson = (path) => JSON.parse(readFileSync(path, 'utf8'))
const role = (page, name) => page.getByRole('button', { name, exact: true })
const heading = (page, name) => page.getByRole('heading', { name, exact: true })

async function startRelay() {
  service = launch(relayExe, [], {
    AINOTIFY_LISTEN: '127.0.0.1:' + relayPort,
    AINOTIFY_DB: join(scratch, 'relay.sqlite3'),
    AINOTIFY_READER_TOKEN: reader, AINOTIFY_WRITERS: JSON.stringify({ 'tauri-ci': writer }),
  })
  await wait('Relay health', async () => (await fetch(relayUrl + '/healthz')).ok)
}

async function startDesktop(show) {
  debugPort = await port()
  launchNumber++
  connection = undefined
  current = launch(desktopExe, show ? ['--show'] : [], {
    AINOTIFY_HOME: home, CODEX_HOME: codex, CLAUDE_CONFIG_DIR: claude, CURSOR_HOOKS_HOME: cursor, OPENCODE_CONFIG_DIR: opencode,
    WEBVIEW2_USER_DATA_FOLDER: join(scratch, 'webview-' + launchNumber),
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: '--remote-debugging-port=' + debugPort,
  })
  assert(current.pid, 'desktop launch')
}

async function pageFor(tray) {
  return wait(tray ? 'tray WebView' : 'settings WebView', async () => {
    if (!connection?.isConnected()) {
      const info = await (await fetch(debugUrl() + '/json/version')).json()
      connection = await chromium.connectOverCDP(info.webSocketDebuggerUrl, { timeout: 2_000 })
    }
    return connection.contexts().flatMap((context) => context.pages())
      .find((page) => page.url().startsWith('http') && page.url().includes('?tray') === tray)
  })
}

function sendWindow(action) {
  const result = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', script, '-Owner', String(current.pid), '-Action', action], { encoding: 'utf8', windowsHide: true })
  assert.equal(result.status, 0, result.stderr)
  if (action === 'memory' || action === 'frame') return JSON.parse(result.stdout)
  if (result.stdout.trim()) console.log(result.stdout.trim())
}

function hookCommands() {
  return readJson(hookFile).hooks.Stop.flatMap(({ hooks }) => hooks)
}

function capture(body) {
  const command = hookCommands().find(({ command }) => command !== otherHook.command).command.split(' ')
  assert.equal(command[0], 'powershell.exe')
  const result = spawnSync(command[0], command.slice(1), {
    input: JSON.stringify({ hook_event_name: 'Stop', cwd: 'C:\\fixture\\示例', session_id: 'ci-session', turn_id: 'ci-turn', last_assistant_message: body }),
    encoding: 'utf8', windowsHide: true,
  })
  assert.equal(result.status, 0, result.stderr)
  assert.equal(result.stdout.trim(), '{}')
}

try {
  await startRelay()
  await startDesktop(true)
  let page = await pageFor(false)
  page.setDefaultTimeout(10_000)
  await heading(page, 'Connection').waitFor()
  await wait('native maximize hit target', () => sendWindow('frame').snap_hit === 9)
  await role(page, 'Maximize').click()
  await role(page, 'Restore').waitFor()
  assert.equal(sendWindow('frame').maximized, true)
  await role(page, 'Restore').click()
  await role(page, 'Maximize').waitFor()
  assert.equal(sendWindow('frame').maximized, false)
  await page.locator('.titlebar-drag').dblclick()
  await role(page, 'Restore').waitFor()
  await role(page, 'Restore').click()
  await role(page, 'Maximize').waitFor()
  await role(page, 'Minimize').click()
  await wait('native minimize', () => sendWindow('frame').minimized)
  sendWindow('restore')
  await wait('native restore', () => !sendWindow('frame').minimized)
  sendWindow('narrow')
  await page.screenshot({ path: join(scratch, 'connection-narrow.png') })
  await wait('narrow navigation without horizontal overflow', () => page.evaluate(() => {
    const body = document.querySelector('main')
    if (window.innerWidth >= 610 || body.scrollWidth > body.clientWidth) {
      throw new Error(`Viewport ${window.innerWidth}, main client ${body.clientWidth}, main scroll ${body.scrollWidth}`)
    }
    return true
  }))
  checks.push('custom caption, Win32 maximize hit target, double click, minimize and narrow layout')
  await page.getByLabel('Device name').fill('CI · Windows')
  await page.getByLabel('Relay URL').fill(relayUrl)
  await page.getByLabel('Writer token').fill(writer)
  await page.getByLabel('Forward the last assistant reply').check()
  await role(page, 'Save changes').click()
  await page.getByText('Settings saved', { exact: true }).waitFor()
  await role(page, 'Test connection').click()
  await page.getByText('Writer credentials verified', { exact: true }).waitFor()
  assert.equal(readJson(stateFile('settings.json')).device_name, 'CI · Windows')
  await page.screenshot({ path: join(scratch, 'connection-light.png') })
  const settingsMemory = sendWindow('memory')
  await page.getByLabel('Relay URL').fill(relayUrl + '/unsaved')
  assert(await role(page, 'Test connection').isDisabled())
  await page.getByLabel('Relay URL').fill(relayUrl)
  checks.push('connection saves credentials and authenticates')

  await role(page, 'Hooks').click()
  const codexRow = page.locator('.hook-row').filter({ has: heading(page, 'Codex') })
  await codexRow.getByRole('button', { name: 'Install', exact: true }).click()
  await codexRow.getByText('Written to config', { exact: true }).waitFor()
  assert.equal(hookCommands().length, 2)
  assert.deepEqual(hookCommands()[0], otherHook)
  await role(page, 'Refresh hooks').click()
  await codexRow.getByRole('button', { name: 'Remove', exact: true }).click()
  await codexRow.getByText('Not installed', { exact: true }).waitFor()
  assert.deepEqual(hookCommands(), [otherHook])
  await codexRow.getByRole('button', { name: 'Install', exact: true }).click()
  await codexRow.getByText('Written to config', { exact: true }).waitFor()
  const claudeRow = page.locator('.hook-row').filter({ has: heading(page, 'Claude Code') })
  await claudeRow.getByRole('button', { name: 'Install', exact: true }).click()
  await claudeRow.getByText('Written to config', { exact: true }).waitFor()
  await claudeRow.getByRole('button', { name: 'Remove', exact: true }).click()
  await claudeRow.getByText('Not installed', { exact: true }).waitFor()
  assert.equal(readJson(join(claude, 'settings.json')).fixture, true)
  const cursorRow = page.locator('.hook-row').filter({ has: heading(page, 'Cursor IDE') })
  await cursorRow.getByRole('button', { name: 'Install', exact: true }).click()
  await cursorRow.getByText('Written to config', { exact: true }).waitFor()
  assert.equal(readJson(join(cursor, 'hooks.json')).hooks.stop.length, 1)
  await cursorRow.getByRole('button', { name: 'Remove', exact: true }).click()
  await cursorRow.getByText('Not installed', { exact: true }).waitFor()
  assert.deepEqual(readJson(join(cursor, 'hooks.json')).hooks, { afterFileEdit: [{ command: 'fixture-other-hook' }] })
  const openCodeRow = page.locator('.hook-row').filter({ has: heading(page, 'OpenCode') })
  await openCodeRow.getByRole('button', { name: 'Install', exact: true }).click()
  await openCodeRow.getByText('Written to config', { exact: true }).waitFor()
  assert.ok(existsSync(join(opencode, 'plugins', 'ainotify.js')))
  await openCodeRow.getByRole('button', { name: 'Remove', exact: true }).click()
  await openCodeRow.getByText('Not installed', { exact: true }).waitFor()
  assert.deepEqual(readdirSync(join(opencode, 'plugins')), ['other.js'])
  await page.screenshot({ path: join(scratch, 'hooks-light.png') })
  checks.push('Codex, Claude Code, Cursor and OpenCode Hook lifecycles preserve unrelated configuration')

  await role(page, 'Appearance').click()
  await page.getByLabel('Theme').selectOption('2')
  await wait('graphite saved', () => readJson(stateFile('appearance.json')).theme === 2)
  await page.getByLabel('Language').selectOption('2')
  await heading(page, '外观').waitFor()
  await role(page, '海蓝').click()
  await wait('accent saved', () => readJson(stateFile('appearance.json')).accent === 1)
  await page.screenshot({ path: join(scratch, 'appearance-graphite.png') })
  await page.getByLabel('主题').selectOption('3')
  await wait('black saved', () => readJson(stateFile('appearance.json')).theme === 3)
  assert.equal(await page.locator('html').getAttribute('data-theme'), 'black')
  await page.getByLabel('主题').selectOption('2')
  await wait('graphite restored', () => readJson(stateFile('appearance.json')).theme === 2)
  checks.push('language, graphite, AMOLED and accent persist')

  await stop(service)
  const body = '完成消息 · AINotify Tauri Windows'
  capture(body)
  const pending = await wait('offline queue', () => {
    const files = readdirSync(stateFile('queue'))
    if (files.length !== 1) return false
    return readJson(join(stateFile('queue'), files[0])).event
  })
  await role(page, '活动').click()
  await page.getByRole('button', { name: '查看事件: Codex', exact: true }).waitFor()
  await page.getByText('等待 Relay', { exact: true }).first().waitFor()
  await page.screenshot({ path: join(scratch, 'activity-pending-graphite.png') })
  await role(page, '关闭窗口').click()
  await wait('settings closed', () => page.isClosed())
  assert.equal(current.exitCode, null)
  await delay(600)
  const trayMemory = sendWindow('memory')
  sendWindow('tray')
  let reopened = await pageFor(true)
  await reopened.getByText('1 待发送', { exact: true }).waitFor()
  await role(reopened, '查看活动').press('Escape').catch((error) => {
    if (!reopened.isClosed()) throw error
  })
  await wait('Escape closes tray popup', () => reopened.isClosed())
  sendWindow('tray')
  reopened = await pageFor(true)
  await role(reopened, '退出').click().catch(() => {})
  await wait('first tray exit', () => current.exitCode !== null)
  checks.push('installed command preserves UTF-8 completion offline and close leaves tray running')

  await startDesktop(false)
  await delay(1_000)
  sendWindow('tray')
  const popup = await pageFor(true)
  await popup.getByText('1 待发送', { exact: true }).waitFor()
  await popup.screenshot({ path: join(scratch, 'tray-pending.png') })
  await role(popup, '查看活动').click()
  page = await pageFor(false)
  await heading(page, '活动').waitFor()
  await startRelay()
  const received = await wait('event received by real Relay', async () => {
    const response = await fetch(relayUrl + '/v1/events/' + pending.id, { headers: { Authorization: 'Bearer ' + reader } })
    return response.ok ? response.json() : false
  })
  assert.equal(received.event?.message ?? received.message, body)
  const confirmation = await wait('local receipt', () => {
    const directory = stateFile('activity')
    if (!existsSync(directory)) return false
    const record = readdirSync(directory).find((file) => file.endsWith(pending.id + '.json'))
    return record && readJson(join(directory, record))
  })
  assert.equal(confirmation.state, 'acknowledged')
  assert.equal(JSON.stringify(confirmation).includes(body), false)
  await page.getByText('已到 Relay', { exact: true }).first().waitFor()
  await page.getByRole('button', { name: '查看事件: Codex', exact: true }).click()
  await page.getByRole('dialog').getByText(pending.id, { exact: true }).waitFor()
  await role(page, '关闭详情').click()
  await page.screenshot({ path: join(scratch, 'activity-confirmed-graphite.png') })
  checks.push('tray popover, offline restart, Relay receipt and metadata-only history')
  await page.evaluate(() => window.__TAURI_INTERNALS__.invoke('exit_app')).catch(() => {})
  await wait('desktop exited', () => current.exitCode !== null)

  const receipt = { status: 'PASS', executable: basename(desktopExe), checks, relay_event: pending.id, memory: { settings: settingsMemory, tray: trayMemory }, output: scratch }
  writeFileSync(join(scratch, 'receipt.json'), JSON.stringify(receipt, null, 2) + '\n')
  console.log(JSON.stringify(receipt, null, 2))
} finally {
  await Promise.all(children.map(stop))
}
