// Invoked by freeze-cherry.py in a new directory containing only the pinned release
// and its generation dependencies. No Electron profile or running app is involved.
'use strict'

const { createHash } = require('node:crypto')
const { existsSync, readFileSync, writeFileSync } = require('node:fs')
const { createRequire } = require('node:module')
const { dirname, join, resolve } = require('node:path')
const { compileFunction } = require('node:vm')

const [root, out, epoch] = process.argv.slice(2)
const load = createRequire(join(root, 'package.json'))
const babel = load('@babel/core')
const sqlite = load('better-sqlite3')
const { drizzle } = load('drizzle-orm/better-sqlite3')
const uuid = load('uuid')
const { paths } = load('./tsconfig.node.json').compilerOptions

// The schema defaults and seeders read the clock and request v4/v7 IDs. Use the
// release commit time and a repeatable byte stream for this isolated DB only.
Date.now = () => Number(epoch)
let sequence = 0
const random = () => createHash('sha256').update(`cherry-studio-2.2.8/${++sequence}`).digest().subarray(0, 16)
const host = {
  uuid: {
    ...uuid,
    v4: () => uuid.v4({ random: random() }),
    v7: () => uuid.v7({ random: random(), msecs: Date.now(), seq: sequence })
  },
  electron: { app: { getPreferredSystemLanguages: () => ['en-US'], getVersion: () => load('./package.json').version } },
  '@logger': { loggerService: { withContext: () => console } },
  '@application': {
    application: {
      getPath(key, ...suffix) {
        switch (key) {
          case 'feature.provider_registry.data': return join(root, 'packages/provider-registry/data', ...suffix)
          case 'feature.provider_registry.override': return join(out, 'profile/override', ...suffix)
          case 'feature.agents.system_workspaces': return join(out, 'profile/workspaces', ...suffix)
          default: throw new Error(`Unexpected application path: ${key}`)
        }
      }
    }
  }
}

// Load just the TypeScript modules reached by the real bootstrap. Lazy imports
// leave unrelated renderer, IPC, and agent runtime services outside this process.
const modules = new Map()
function upstream(id, parent = root) {
  if (Object.hasOwn(host, id)) return host[id]
  if (id === '@main/core/lifecycle') id = '@main/core/lifecycle/event'
  const wildcard = id.split('/')[0] + '/*'
  const runtime = /^@cherrystudio\/(agent-runtime[\w-]*)\/(\w+)$/.exec(id)
  if (paths[id]) {
    id = resolve(root, paths[id][0])
  } else if (paths[wildcard]) {
    id = resolve(root, paths[wildcard][0].replace('*', id.slice(wildcard.length - 1)))
  } else if (runtime) {
    id = join(root, 'packages', runtime[1], 'src', runtime[2])
  } else if (id.startsWith('.')) {
    id = resolve(parent, id)
  } else {
    return load(id)
  }
  if (id.endsWith('.js')) id = id.slice(0, -3)
  if (id.endsWith('.json')) return load(id)
  const file = id.endsWith('.ts') ? id : existsSync(`${id}.ts`) ? `${id}.ts` : join(id, 'index.ts')
  if (modules.has(file)) return modules.get(file)
  const { code } = babel.transformSync(readFileSync(file, 'utf8'), {
    filename: file,
    babelrc: false,
    configFile: false,
    plugins: [
      [load('@babel/plugin-transform-typescript'), { allowDeclareFields: true }],
      [load('@babel/plugin-transform-modules-commonjs'), { lazy: () => true }]
    ]
  })
  const exports = {}
  modules.set(file, exports)
  compileFunction(code, ['require', 'exports'], { filename: file })(name => upstream(name, dirname(file)), exports)
  return exports
}

const { runMigrations } = upstream('@data/db/runMigrations')
const { registerSqliteFunctions } = upstream('@data/db/sqliteFunctions')
const { CUSTOM_SQL_STATEMENTS } = upstream('@data/db/customSqls')
const { SeedRunner } = upstream('@data/db/seeding/SeedRunner')
const { seeders } = upstream('@data/db/seeding/seederRegistry')
const client = new sqlite(join(out, 'empty.sqlite'))
try {
  registerSqliteFunctions(client)
  const db = drizzle({ client, casing: 'snake_case' })
  client.pragma('journal_mode = WAL')
  client.pragma('synchronous = NORMAL')
  client.pragma('foreign_keys = ON')
  client.pragma('busy_timeout = 5000')
  const { violations } = runMigrations(db, join(root, 'migrations/sqlite-drizzle'))
  if (violations.length) throw new Error('Foreign key violation during bootstrap')
  new SeedRunner(db).runAll(seeders)

  // Remove only the welcome topic and built-in agents' initial sessions (including
  // their root messages by cascade). Workspace paths are host-local. Keep the
  // seeded agents, assistant, catalogs, preferences, and bootstrap journals.
  client.exec(`
    DELETE FROM topic;
    DELETE FROM agent_session;
    DELETE FROM agent_workspace;
    INSERT INTO message_fts(message_fts) VALUES('rebuild');
    INSERT INTO agent_session_message_fts(agent_session_message_fts) VALUES('rebuild');
  `)
  client.pragma('journal_mode = DELETE')
  client.exec('VACUUM')
  writeFileSync(join(out, 'custom.sql'), CUSTOM_SQL_STATEMENTS.join(';\n\n') + ';\n')
} finally {
  client.close()
}
