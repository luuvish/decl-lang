// Smoke-test the publishable artifact exactly the way a user gets it:
// `npm pack` the tarball, install it into a scratch project, and drive
// the installed `decl` / `decl-lsp` binaries and the library entry.
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { createHash } from 'node:crypto';

const impl = resolve(import.meta.dirname, '..');
// npm hands its own settings to lifecycle scripts as npm_config_* (a
// `--dry-run` or `-w` on the `npm publish` that runs this smoke would turn
// the scratch install below into a no-op); the child processes get an
// environment without them
const env = Object.fromEntries(
  Object.entries(process.env).filter(([k]) => !/^npm_(config|package)_/i.test(k)),
);
const run = (cmd, args, opts = {}) => execFileSync(cmd, args, { encoding: 'utf8', env, ...opts });
let pass = 0,
  fail = 0;
const check = (name, cond, detail = '') => {
  if (cond) {
    pass++;
    console.log(`  ok   ${name}`);
  } else {
    fail++;
    console.log(`  FAIL ${name} ${detail}`);
  }
};

// 1. pack (npm 11 reports an array of one entry, npm 12 an object keyed by package name)
const packOut = JSON.parse(run('npm', ['pack', '--json', '--silent'], { cwd: impl }));
const { filename, size, unpackedSize, files } = Array.isArray(packOut)
  ? packOut[0]
  : Object.values(packOut)[0];
const tarball = join(impl, filename);
check(
  `tarball built: ${filename} (${(size / 1024).toFixed(0)} KB packed, ${(unpackedSize / 1024).toFixed(0)} KB unpacked)`,
  existsSync(tarball),
);
const names = files.map((f) => f.path);
check(
  'tarball carries dist bins, wasm, README, LICENSE',
  [
    'dist/cli.js',
    'dist/lsp.js',
    'dist/index.js',
    'dist/tree-sitter-decl.wasm',
    'README.md',
    'LICENSE',
    'package.json',
  ].every((f) => names.includes(f)),
  names.join(' '),
);
check(
  'tarball ships no sources or tests',
  !names.some((f) => f.startsWith('src/') || f.startsWith('test/')),
);
const sha = createHash('sha256').update(readFileSync(tarball)).digest('hex');
console.log(`  sha256 ${sha}`);

// 2. install into a scratch project
const dir = mkdtempSync(join(tmpdir(), 'decl-smoke-'));
writeFileSync(join(dir, 'package.json'), '{"name":"smoke","private":true}');
run('npm', ['install', '--silent', '--no-audit', '--no-fund', tarball], { cwd: dir });
const bin = join(dir, 'node_modules', '.bin', 'decl');
check('decl binary installed', existsSync(bin));
if (!existsSync(bin)) {
  console.log(
    `\nTOTAL ${pass} ok, ${fail} failed (the installed package has no decl binary; the rest cannot run)`,
  );
  process.exit(1);
}

// 3. drive the installed CLI
writeFileSync(
  join(dir, 't.decl'),
  'type T = { a: int, b = a * 2 }\nexport output t: T = { a: 21 }\n',
);
const ev = spawnSync(bin, ['evaluate', join(dir, 't.decl'), '--output', 't'], {
  encoding: 'utf8',
  env,
});
check(
  'installed decl evaluates',
  ev.status === 0 && ev.stdout.trim() === '{"a":21,"b":42}',
  ev.stderr + ev.stdout,
);
writeFileSync(join(dir, 'bad.decl'), 'type Bad = 10..3\n');
const chk = spawnSync(bin, ['check', join(dir, 'bad.decl')], { encoding: 'utf8', env });
check(
  'installed decl checks (wasm resolved from dist/)',
  chk.status === 1 && chk.stderr.includes('E4011'),
  chk.stderr,
);
writeFileSync(join(dir, 'm.decl'), 'const x=1+2\n');
const fmt = spawnSync(bin, ['fmt', join(dir, 'm.decl')], { encoding: 'utf8', env });
check(
  'installed decl fmt',
  fmt.status === 0 && readFileSync(join(dir, 'm.decl'), 'utf8') === 'const x = 1 + 2\n',
  fmt.stderr,
);

// 4. the LSP binary answers initialize
const lsp = join(dir, 'node_modules', '.bin', 'decl-lsp');
const body = JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {} });
const exitBody = JSON.stringify({ jsonrpc: '2.0', method: 'exit' });
const frame = (b) => `Content-Length: ${Buffer.byteLength(b)}\r\n\r\n${b}`;
const l = spawnSync(lsp, [], {
  encoding: 'utf8',
  input: frame(body) + frame(exitBody),
  timeout: 20000,
});
check(
  'installed decl-lsp initializes, then exits on request',
  l.status === 0 && l.stdout.includes('"hoverProvider":true'),
  `status ${l.status} ${(l.stderr ?? '').slice(0, 200)}`,
);

// 5. the library entry
writeFileSync(
  join(dir, 'lib.mjs'),
  `
import { initParser, parseSource, checkModule } from 'decl-lang';
await initParser();
const { decls, errors } = parseSource('type P = 1..65535');
console.log(JSON.stringify({ errors: errors.length, checks: checkModule(decls).length, decls: decls.length }));
`,
);
const lib = spawnSync('node', [join(dir, 'lib.mjs')], { encoding: 'utf8', cwd: dir });
check(
  'library entry importable',
  lib.status === 0 && lib.stdout.trim() === '{"errors":0,"checks":0,"decls":1}',
  lib.stderr + lib.stdout,
);

// 6. zero-WASM core schema entry (`decl-lang/core` without calling initParser)
writeFileSync(
  join(dir, 'core-schema.mjs'),
  `
import { Type, TypeCompiler, toJsonSchema } from 'decl-lang/core';
const Cfg = Type.Object({
  host: Type.Default(Type.String(), 'localhost'),
  port: Type.Integer({ minimum: 1, maximum: 65535 }),
});
const compiled = TypeCompiler.compile(Cfg);
const parsed = compiled.parse({ port: 8080 });
const js = toJsonSchema(compiled);
console.log(JSON.stringify({ host: parsed.host, port: parsed.port, fidelity: js.fidelity, schema: js.schema.$schema }));
`,
);
const coreLib = spawnSync('node', [join(dir, 'core-schema.mjs')], { encoding: 'utf8', cwd: dir });
check(
  'decl-lang/core schema + json-schema runs without initParser',
  coreLib.status === 0 &&
    coreLib.stdout.trim() ===
      '{"host":"localhost","port":8080,"fidelity":"exact","schema":"https://json-schema.org/draft/2020-12/schema"}',
  coreLib.stderr + coreLib.stdout,
);

// 7. zero-WASM Stage 3 transitions & pure adapters (`decl-lang/core` without calling initParser)
writeFileSync(
  join(dir, 'core-transition.mjs'),
  `
import { Assert, Expr, Transition, Type, stateHash, toGuard, toReducer } from 'decl-lang/core';
const Item = Type.Object({ id: Type.String(), count: Type.Integer({ minimum: 0 }) }, { name: 'Item' });
const Counter = Type.Object({ items: Type.Array(Item) }, { name: 'Counter' });
const Bump = Type.Object({ type: Type.Literal('bump'), id: Type.String(), delta: Type.Integer() }, { name: 'Bump' });
const contract = Transition.define({
  name: 'SmokeCounter',
  state: Counter,
  event: Bump,
  types: { Item, Counter, Bump },
  identities: [Transition.identity(Item, ['id'])],
  entityInvariants: [Transition.monotonic(Item, 'count', 'non_decreasing')],
  transitions: {
    bump: Transition.fn({
      tagField: 'type',
      tagValue: 'bump',
      event: Bump,
      preconditions: ({ event }) => [Assert('pos_delta', event.delta.ge(1))],
      compute: ({ before, event }) =>
        Expr.with(before, {
          items: Expr.comp([{ iter: before.items, as: 'c' }], (c) =>
            Expr.if(c.prop('id').eq(event.id), Expr.with(c, { count: c.prop('count').add(event.delta) }), c),
          ),
        }),
    }),
  },
});
const s0 = { items: [{ id: 'a', count: 1 }] };
const guard = toGuard(contract);
const reduce = toReducer(contract);
const s1 = reduce(s0, { type: 'bump', id: 'a', delta: 2 });
console.log(JSON.stringify({
  guardOk: guard(s0, { type: 'bump', id: 'a', delta: 2 }),
  guardBad: guard(s0, { type: 'bump', id: 'a', delta: 0 }),
  count: s1.items[0].count,
  hashDiffers: /^[0-9a-f]{64}$/.test(stateHash(s0, contract)) && stateHash(s0, contract) !== stateHash(s1, contract),
}));
`,
);
const stage3Lib = spawnSync('node', [join(dir, 'core-transition.mjs')], {
  encoding: 'utf8',
  cwd: dir,
});
check(
  'decl-lang/core Stage 3 transitions & adapters run without initParser',
  stage3Lib.status === 0 &&
    stage3Lib.stdout.trim() === '{"guardOk":true,"guardBad":false,"count":3,"hashDiffers":true}',
  stage3Lib.stderr + stage3Lib.stdout,
);

const mcpVer = spawnSync(bin, ['mcp', '--version'], { encoding: 'utf8', env });
check(
  'installed decl mcp --version',
  mcpVer.status === 0 && mcpVer.stdout.trim().startsWith('decl-mcp '),
  mcpVer.stderr + mcpVer.stdout,
);

const mcpSessionInput =
  [
    JSON.stringify({
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: { protocolVersion: '2025-03-26' },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 2,
      method: 'tools/call',
      params: { name: 'model_evaluate', arguments: { model_id: 't' } },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 3,
      method: 'tools/call',
      params: { name: 'policy_register_model', arguments: { model_id: 't', model_ir_json: '{}' } },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 4,
      method: 'tools/call',
      params: { name: 'audit_log', arguments: {} },
    }),
  ].join('\n') + '\n';
const mcpStdio = spawnSync(
  bin,
  ['mcp', '--model', `t=${join(dir, 't.decl')}`, '--rule-policy', 'locked'],
  {
    encoding: 'utf8',
    env,
    input: mcpSessionInput,
    timeout: 20000,
  },
);
let mcpStdioOk = mcpStdio.status === 0;
if (mcpStdioOk) {
  try {
    const resLines = mcpStdio.stdout
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line));
    mcpStdioOk =
      resLines.length === 4 &&
      resLines[0]?.result?.protocolVersion === '2025-03-26' &&
      resLines[1]?.result?.structuredContent?.ok === true &&
      resLines[1]?.result?.structuredContent?.outputs?.t?.b === 42 &&
      resLines[2]?.result?.isError === true &&
      resLines[2]?.result?.structuredContent?.error?.code === 'AUTH_RULE_LOCKED' &&
      resLines[3]?.result?.structuredContent?.chain_valid === true &&
      resLines[3]?.result?.structuredContent?.denied_count === 1;
  } catch {
    mcpStdioOk = false;
  }
}
check(
  'installed decl mcp stdio session enforces locked policy and audit chain',
  mcpStdioOk,
  mcpStdio.stderr + mcpStdio.stdout,
);

writeFileSync(
  join(dir, 'core-mcp.mjs'),
  `
import {
  AgentWorkspace,
  Assert,
  Expr,
  McpServerCore,
  Transition,
  Type,
  TypeCompiler,
  tpl,
} from 'decl-lang/core';
const Port = Type.Object(
  { name: Type.String(), vlan: Type.Integer({ minimum: 1, maximum: 4094 }) },
  ($) => ({
    derived: { effective_vlan: [Type.Integer(), $.vlan] },
    asserts: [
      Assert('no_reserved_vlan', Expr.name('effective_vlan').ne(1002), {
        severity: 'error',
        message: tpl\`vlan \${$.vlan} is reserved\`,
      }),
    ],
  }),
  { name: 'PortConfig' },
);
const Item = Type.Object({ id: Type.String(), count: Type.Integer({ minimum: 0 }) }, { name: 'Item' });
const Counter = Type.Object({ items: Type.Array(Item) }, { name: 'Counter' });
const Bump = Type.Object({ type: Type.Literal('bump'), id: Type.String(), delta: Type.Integer() }, { name: 'Bump' });
const contract = Transition.define({
  name: 'SmokeMcpCounter',
  state: Counter,
  event: Bump,
  types: { Item, Counter, Bump },
  identities: [Transition.identity(Item, ['id'])],
  transitions: {
    bump: Transition.fn({
      tagField: 'type',
      tagValue: 'bump',
      event: Bump,
      preconditions: ({ event }) => [Assert('pos_delta', event.delta.ge(1))],
      compute: ({ before, event }) =>
        Expr.with(before, {
          items: Expr.comp([{ iter: before.items, as: 'c' }], (c) =>
            Expr.if(c.prop('id').eq(event.id), Expr.with(c, { count: c.prop('count').add(event.delta) }), c),
          ),
        }),
    }),
  },
});
const ws = new AgentWorkspace({ policy: { rule_policy: 'locked' } });
ws.registerSchema('port', TypeCompiler.compile(Port));
ws.registerTransition('counter', contract);
const openaiTools = ws.toToolDefinitions('openai');
const toolNamesOk =
  openaiTools.every((t) => /^[a-zA-Z0-9_-]{1,64}$/.test(t.function.name)) &&
  !openaiTools.some((t) => t.function.name.startsWith('policy_register_'));
const srv = new McpServerCore(ws);
const exp = JSON.parse(srv.handleLine(JSON.stringify({
  jsonrpc: '2.0',
  id: 1,
  method: 'tools/call',
  params: { name: 'model_explain', arguments: { model_id: 'port', value: { name: 'eth0', vlan: 1002 } } },
}))).result.structuredContent;
const tr = JSON.parse(srv.handleLine(JSON.stringify({
  jsonrpc: '2.0',
  id: 2,
  method: 'tools/call',
  params: {
    name: 'transition_check',
    arguments: {
      transition_id: 'counter',
      operation: 'check',
      transition: 'bump',
      before: { items: [{ id: 'a', count: 1 }] },
      event: { type: 'bump', id: 'a', delta: 2 },
      after: { items: [{ id: 'a', count: 3 }] },
    },
  },
}))).result.structuredContent;
console.log(JSON.stringify({
  toolNamesOk,
  explainOk: exp.ok === false,
  hasEditableVlan: exp.editable_inputs.some((x) => x.member === 'vlan'),
  hasNonEditableDerived: exp.non_editable_slots.some((x) => x.member === 'effective_vlan' && x.member_kind === 'derived'),
  transitionOk: tr.ok === true,
  chain: ws.verifyAuditChain(),
}));
`,
);
const stage4Lib = spawnSync('node', [join(dir, 'core-mcp.mjs')], {
  encoding: 'utf8',
  cwd: dir,
});
check(
  'decl-lang/core Stage 4 AgentWorkspace & McpServerCore workflow runs without initParser',
  stage4Lib.status === 0 &&
    stage4Lib.stdout.trim() ===
      '{"toolNamesOk":true,"explainOk":true,"hasEditableVlan":true,"hasNonEditableDerived":true,"transitionOk":true,"chain":true}',
  stage4Lib.stderr + stage4Lib.stdout,
);

rmSync(tarball, { force: true });
rmSync(dir, { recursive: true, force: true });

console.log(`\nTOTAL ${pass} ok, ${fail} failed`);
process.exitCode = fail > 0 ? 1 : 0;
