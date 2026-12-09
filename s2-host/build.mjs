// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFile, mkdir, mkdtempDisposable, readFile, readdir, realpath, symlink, writeFile } from 'node:fs/promises'
import { isBuiltin } from 'node:module'
import { tmpdir } from 'node:os'
import { basename, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { build, version as esbuildVersion } from 'esbuild'

const hostDir = fileURLToPath(new URL('.', import.meta.url))
const pin = JSON.parse(await readFile(join(hostDir, 'harness.lock.json'), 'utf8'))
const [sourcePath, outputPath] = process.argv.slice(2)
if (process.argv.length !== 4 || !isAbsolute(sourcePath) || !isAbsolute(outputPath)) {
  throw new Error('Usage: npm run build -- /absolute/path/to/harness /absolute/path/to/output')
}
const source = await realpath(sourcePath)
const output = resolve(outputPath)
const upstream = (...args) => execFileSync('git', ['-C', source, ...args], {
  encoding: 'utf8', maxBuffer: 32 * 1024 * 1024,
})
if (upstream('rev-parse', 'HEAD').trim() !== pin.commit || upstream('rev-parse', 'HEAD^{tree}').trim() !== pin.tree
    || upstream('status', '--porcelain') !== '') {
  throw new Error('The DeepSeek Harness checkout must be clean and match the pinned commit and tree')
}
const cordis = JSON.parse(await readFile(join(source, 'vendor/cordis/package.json'), 'utf8'))
if (cordis.version !== pin.cordis) throw new Error('The pinned source has an incompatible Cordis version')

const thirdParty = new Map()
const hostSource = join(hostDir, 'src')
const moduleRoot = join(hostDir, 'node_modules')
const contains = (base, path) => relative(base, path).split(sep)[0] !== '..' && !isAbsolute(relative(base, path))
const lockBytes = await readFile(join(hostDir, 'package-lock.json'))
const lock = JSON.parse(lockBytes)
if (process.versions.node !== lock.packages[''].engines.node) throw new Error('Use the locked Node.js version')
const builder = lock.packages['node_modules/esbuild']
if (esbuildVersion !== builder.version) throw new Error('Use the locked esbuild version')

// esbuild embeds working-directory-relative module IDs in CommonJS wrappers.
await using stage = await mkdtempDisposable(join(tmpdir(), 'onboard-s2-'))
const moduleRoots = new Map([['harness', source], ['host', hostSource], ['node_modules', moduleRoot]])
await Promise.all([...moduleRoots].map(([name, root]) => symlink(root, join(stage.path, name), 'dir')))
const result = await build({
  absWorkingDir: stage.path,
  tsconfig: 'harness/tsconfig.base.json',
  nodePaths: [join(stage.path, 'node_modules')],
  entryPoints: ['host/service.mjs'],
  preserveSymlinks: true,
  outfile: join(output, 'lib', 'host.mjs'),
  platform: 'node',
  target: 'node26',
  format: 'esm',
  bundle: true,
  minifyWhitespace: true,
  legalComments: 'eof',
  write: false,
  metafile: true,
  banner: { js: [
    '#!/usr/bin/env node',
    '// SPDX-FileCopyrightText: 2026 mimicverse.ai',
    '// SPDX-License-Identifier: GPL-3.0-only',
    'import { createRequire as createBundleRequire } from "node:module";',
    'const require = createBundleRequire(import.meta.url);',
  ].join('\n') },
})
// The pinned LLM transport reads its own package manifest relative to its module.
const llmManifest = 'packages/llm/llm/package.json'
const vendoredLicenses = ['cordis', 'cosmokit', 'schemastery']
const repositoryInputs = new Set([
  llmManifest, 'tsconfig.base.json', 'vendor/cordis/package.json', 'LICENSE',
  ...vendoredLicenses.map(name => `vendor/${name}/LICENSE`),
])
const modules = Object.keys(result.metafile.inputs).sort()
for (const input of modules) {
  const namespace = input.split(sep, 1)[0]
  const root = moduleRoots.get(namespace)
  const path = await realpath(resolve(stage.path, input))
  if (!root || !contains(root, path)) throw new Error(`Unexpected S2 build input: ${input}`)
  if (namespace === 'node_modules') {
    const parts = relative(moduleRoot, path).split(sep)
    const name = parts[0].startsWith('@') ? `${parts[0]}/${parts[1]}` : parts[0]
    if (!Object.hasOwn(lock.packages[''].dependencies, name)) {
      throw new Error(`Unpinned dependency reached the S2 host: ${name}`)
    }
    if (!thirdParty.has(name)) {
      const { version, integrity } = lock.packages[`node_modules/${name}`]
      const manifest = JSON.parse(await readFile(join(moduleRoot, name, 'package.json'), 'utf8'))
      if (manifest.version !== version) throw new Error(`Use the locked npm package: ${name}`)
      thirdParty.set(name, { version, integrity })
    }
  } else if (namespace === 'harness') {
    repositoryInputs.add(relative(source, path))
  }
}
for (const { imports } of Object.values(result.metafile.outputs)) {
  if (imports.some(entry => !entry.external || !isBuiltin(entry.path))) {
    throw new Error('The S2 bundle has a non-builtin runtime import')
  }
}
const blobs = new Map(upstream('ls-tree', '-rz', 'HEAD', '--', 'packages', 'vendor', 'LICENSE', 'tsconfig.base.json')
  .split('\0').filter(Boolean).map(entry => {
    const end = entry.indexOf('\t')
    return [entry.slice(end + 1), entry.slice(0, end).split(' ')[2]]
  }))
for (const path of repositoryInputs) {
  const bytes = await readFile(join(source, path))
  const blob = createHash('sha1').update(`blob ${bytes.length}\0`).update(bytes).digest('hex')
  if (blobs.get(path) !== blob) throw new Error(`S2 source differs from the pinned tree: ${path}`)
}

const hash = bytes => createHash('sha256').update(bytes).digest('hex')
const licenses = join(output, 'licenses')
await mkdir(licenses, { recursive: true })
if ((await readdir(output)).some(name => name !== 'licenses') || (await readdir(licenses)).length) {
  throw new Error('The S2 output directory must be empty')
}
await copyFile(join(hostDir, '../LICENSE'), join(licenses, 'mimicverse.txt'))
for (const vendor of vendoredLicenses) {
  await copyFile(join(source, 'vendor', vendor, 'LICENSE'), join(licenses, `${vendor}.txt`))
}
await copyFile(join(source, 'LICENSE'), join(licenses, 'deepseek-harness.txt'))
await writeFile(join(licenses, 'deepseek-harness-notices.md'), upstream('show', 'HEAD:THIRD_PARTY_NOTICES.md'))
for (const name of thirdParty.keys()) {
  const directory = join(moduleRoot, name)
  const license = (await readdir(directory)).find(file => /^licen[sc]e(?:\..*)?$/i.test(file))
  if (!license) throw new Error(`License is missing for ${name}`)
  await copyFile(join(directory, license), join(licenses, `${name}.txt`))
}
const [file] = result.outputFiles
await mkdir(join(output, 'lib'))
await writeFile(file.path, file.contents, { mode: 0o755 })
const metadata = await readFile(join(source, llmManifest))
await writeFile(join(output, 'package.json'), metadata)
const files = { [`lib/${basename(file.path)}`]: hash(file.contents), 'package.json': hash(metadata) }
for (const name of (await readdir(licenses)).sort()) {
  files[`licenses/${name}`] = hash(await readFile(join(licenses, name)))
}
await writeFile(join(output, 'build.json'), JSON.stringify({
  harnessRepository: pin.repository, harnessCommit: pin.commit, harnessTree: pin.tree, cordisVersion: pin.cordis,
  nodeVersion: process.versions.node, inputs: [...repositoryInputs, 'THIRD_PARTY_NOTICES.md'].sort(), modules,
  esbuild: { version: builder.version, integrity: builder.integrity },
  dependencyLockSha256: hash(lockBytes),
  packages: Object.fromEntries([...thirdParty].sort(([left], [right]) => left.localeCompare(right))),
  files,
}, null, 2) + '\n')
