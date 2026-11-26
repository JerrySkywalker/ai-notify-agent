import { spawnSync } from 'node:child_process'
import { copyFileSync, mkdirSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const repo = fileURLToPath(new URL('../../', import.meta.url))
const targetDir = resolve(repo, process.env.CARGO_TARGET_DIR || 'target')
const rustc = spawnSync('rustc', ['-vV'], { encoding: 'utf8' })
if (rustc.status !== 0) throw new Error('Could not read the local Rust target')
const target = rustc.stdout.match(/^host: (.+)$/m)?.[1].trim()
if (!target) throw new Error('Rust did not report a local target triple')

const result = spawnSync('cargo', ['build', '--locked', '--release', '--bin', 'ai-notify-agent', '--target-dir', targetDir], {
  cwd: repo, stdio: 'inherit',
})
if (result.status !== 0) process.exit(result.status ?? 1)

const binaries = join(repo, 'desktop', 'src-tauri', 'binaries')
mkdirSync(binaries, { recursive: true })
const suffix = process.platform === 'win32' ? '.exe' : ''
copyFileSync(join(targetDir, 'release', 'ai-notify-agent' + suffix), join(binaries, 'ai-notify-agent-' + target + suffix))
