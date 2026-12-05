import { spawn } from 'node:child_process'
import { copyFileSync, mkdirSync, readdirSync, statSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { performance } from 'node:perf_hooks'

const desktop = fileURLToPath(new URL('../', import.meta.url))
const native = process.argv.includes('--native')
const bundle = process.argv.includes('--bundle')
const npmCli = process.env.npm_execpath
if (!npmCli) throw new Error('Run this script with npm run ci')

const target = resolve(desktop, '../build/tauri-local-ci')
const output = resolve(desktop, '../build/tauri-acceptance')
const env = { ...process.env, CARGO_TARGET_DIR: target, CARGO_INCREMENTAL: '0' }

function bytes(dir) {
  try {
    return readdirSync(dir, { withFileTypes: true }).reduce((total, entry) => {
      const path = join(dir, entry.name)
      try { return total + (entry.isDirectory() ? bytes(path) : statSync(path).size) }
      catch (error) { if (error.code === 'ENOENT') return total; throw error }
    }, 0)
  } catch (error) {
    if (error.code === 'ENOENT') return 0
    throw error
  }
}

const baselineBytes = bytes(target)
let peakBytes = baselineBytes
const artifacts = []
function sample() { peakBytes = Math.max(peakBytes, bytes(target)) }

async function run(executable, args, track = false) {
  const child = spawn(executable, args, { cwd: desktop, env, stdio: 'inherit' })
  const monitor = track ? setInterval(sample, 2500) : undefined
  try {
    const code = await new Promise((done, fail) => {
      child.once('error', fail)
      child.once('exit', done)
    })
    if (code !== 0) throw new Error(`${executable} failed with status ${code}`)
  } finally {
    clearInterval(monitor)
    if (track) sample()
  }
}

const npm = (args, track) => run(process.execPath, [npmCli, ...args], track)
const start = performance.now()
await npm(['ci', '--no-audit', '--no-fund'])
await npm(['run', 'check'])
await npm(['run', 'build'])
if (native || bundle) {
  await run(process.execPath, ['scripts/stage-agent.mjs'], true)
  await run('cargo', ['fmt', '--manifest-path', 'src-tauri/Cargo.toml', '--check'])
  if (bundle) {
    const bundles = process.platform === 'win32' ? 'nsis' : process.platform === 'darwin' ? 'dmg' : 'deb'
    const tauriCli = join(desktop, 'node_modules', '@tauri-apps', 'cli', 'tauri.js')
    await run(process.execPath, [tauriCli, 'build', '--bundles', bundles, '--', '--locked'], true)
    const source = join(target, 'release', 'bundle', bundles)
    const destination = join(output, 'installers', process.platform + '-' + process.arch)
    mkdirSync(destination, { recursive: true })
    const extension = bundles === 'nsis' ? '.exe' : '.' + bundles
    for (const name of readdirSync(source).filter((file) => file.endsWith(extension))) {
      const installer = join(destination, name)
      copyFileSync(join(source, name), installer)
      artifacts.push(installer)
    }
    if (!artifacts.length) throw new Error('No desktop installer produced')
  } else {
    await run('cargo', ['build', '--locked', '--release', '--manifest-path', 'src-tauri/Cargo.toml', '--features', 'custom-protocol'], true)
  }
}

const mode = bundle ? 'bundle' : native ? 'native' : 'web'
const receipt = {
  platform: process.platform, arch: process.arch, mode,
  elapsed_seconds: Math.round((performance.now() - start) / 1000),
  target_dir: target, initial_bytes: baselineBytes, peak_sample_bytes: peakBytes, final_bytes: bytes(target), artifacts,
}
mkdirSync(output, { recursive: true })
writeFileSync(join(output, 'build-' + process.platform + '-' + mode + '.json'), JSON.stringify(receipt, null, 2) + '\n')
console.log(JSON.stringify(receipt, null, 2))
