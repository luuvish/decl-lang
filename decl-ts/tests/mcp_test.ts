import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import {
  AgentWorkspace,
  Assert,
  Expr,
  Type,
  TypeCompiler,
  connectMcpServer,
  serializeTransitionIr,
  tpl,
  verifyAuditChain,
} from '../src/core.ts';
import { buildFabricFixtures, root, runAll, type McpSessionSpec } from '../scripts/mcp-corpus.ts';

function readExpectedJson(): unknown {
  return JSON.parse(readFileSync(resolve(root, 'tests/mcp/expected.json'), 'utf8'));
}

void test('Stage 4 MCP corpus parity against tests/mcp/expected.json', () => {
  const { answers } = runAll();
  const expected = readExpectedJson();
  assert.deepEqual(answers, expected);
  assert.equal(JSON.stringify(answers), JSON.stringify(expected));
});

void test('mcp.ts maintains zero-parser, zero-WASM, and zero-node:* isolation', () => {
  const src = readFileSync(resolve(root, 'decl-ts/src/mcp.ts'), 'utf8');
  assert.equal(/from ['"]\.\/parse\.ts['"]/.test(src), false);
  assert.equal(/from ['"]\.\/node\.ts['"]/.test(src), false);
  assert.equal(/from ['"]\.\/fmt\.ts['"]/.test(src), false);
  assert.equal(/from ['"]node:/.test(src), false);
  assert.equal(/web-tree-sitter/.test(src), false);

  const script = `
    import { AgentWorkspace, McpServerCore, Type, TypeCompiler } from './decl-ts/src/core.ts';
    const S = Type.Object({ n: Type.Integer({ minimum: 1 }) }, { name: 'Box' });
    const compiled = TypeCompiler.compile(S);
    const ws = new AgentWorkspace({ policy: { rule_policy: 'locked' } });
    ws.registerSchema('box', compiled);
    const srv = new McpServerCore(ws);
    const out = JSON.parse(srv.handleLine(JSON.stringify({
      jsonrpc: '2.0',
      id: 1,
      method: 'tools/call',
      params: { name: 'model_validate', arguments: { model_id: 'box', value: { n: 0 } } },
    })));
    console.log(JSON.stringify({ ok: out.result.structuredContent.ok, validChain: ws.verifyAuditChain() }));
  `;
  const stdout = execFileSync(process.execPath, ['--input-type=module', '-e', script], {
    cwd: root,
    encoding: 'utf8',
  });
  assert.deepEqual(JSON.parse(stdout.trim()), { ok: false, validChain: true });
});

void test('in-process CompiledSchema & JSON Schema registration + repair loop + connectMcpServer', () => {
  const PortSchema = Type.Object(
    {
      name: Type.String(),
      vlan: Type.Integer({ minimum: 1, maximum: 4094 }),
    },
    ($) => ({
      derived: {
        effective_vlan: [Type.Integer(), $.vlan],
        label: [Type.String(), tpl`${$.name}:${$.vlan}`],
      },
      asserts: [
        Assert('no_reserved_vlan', Expr.name('effective_vlan').ne(1002), {
          severity: 'error',
          message: tpl`vlan ${$.vlan} is reserved`,
        }),
      ],
    }),
    { name: 'PortConfig' },
  );
  const compiledSchema = TypeCompiler.compile(PortSchema);
  const fx = buildFabricFixtures();

  const ws = new AgentWorkspace({ policy: { rule_policy: 'locked' } });
  const r1 = ws.registerSchema('port_schema', compiledSchema);
  const r2 = ws.registerSchema('raw_json_schema', {
    $schema: 'https://json-schema.org/draft/2020-12/schema',
    type: 'object',
    properties: { count: { type: 'integer', minimum: 1 } },
    required: ['count'],
    additionalProperties: false,
  });
  assert.equal(r1.portable, true);
  assert.equal(r2.portable, true);

  // Explain on CompiledSchema strips `__value` cleanly
  const bad = ws.callTool('model_explain', {
    model_id: 'port_schema',
    value: { name: 'eth0', vlan: 1002 },
  });
  assert.equal(bad.is_error, false);
  assert.equal(bad.structured.ok, false);
  const nonEd = bad.structured.non_editable_slots as { member: string; member_kind: string }[];
  const ed = bad.structured.editable_inputs as { member: string; member_kind: string }[];
  assert.ok(ed.some((e) => e.member === 'vlan'));
  assert.equal(
    nonEd.some((e) => e.member === 'effective_vlan' && e.member_kind === 'derived'),
    true,
  );

  // Raw Draft 2020-12 JSON Schema validates cleanly
  const rawBad = ws.callTool('model.validate', {
    model_id: 'raw_json_schema',
    value: { count: 0 },
  });
  assert.equal(rawBad.structured.ok, false);
  const rawOk = ws.callTool('model.validate', {
    model_id: 'raw_json_schema',
    value: { count: 5 },
  });
  assert.equal(rawOk.structured.ok, true);

  // connectMcpServer transport helper + transition resource
  ws.registerTransition('fabric_ops', serializeTransitionIr(fx.fabricTransition), { pinned: true });
  const sent: string[] = [];
  const onLine = connectMcpServer(ws, { send: (line) => sent.push(line) });
  onLine(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }));
  assert.equal(sent.length, 0);
  onLine(
    JSON.stringify({
      jsonrpc: '2.0',
      id: 9,
      method: 'resources/read',
      params: { uri: 'decl://transitions/fabric_ops/summary' },
    }),
  );
  assert.equal(sent.length, 1);
  const res9 = JSON.parse(sent[0]) as { result?: { contents?: { text: string }[] } };
  assert.equal(res9.result?.contents?.[0]?.text.includes('reassign_uplink'), true);
});

void test('AuditRecord hash chain detects tampering and truncation', () => {
  const ws = new AgentWorkspace({ policy: { rule_policy: 'locked' } });
  const fx = buildFabricFixtures();
  ws.registerModel('fabric', fx.fabricIrText, { source: 'fabric.ir.json' });
  ws.callTool('registry_list');
  ws.callTool('model_describe', { model_id: 'fabric' });
  ws.callTool('policy_register_model', {
    model_id: 'fabric_new',
    model_ir_json: fx.fabricIrText,
  });

  const clean = ws.auditRecords();
  assert.equal(clean.length, 4);
  assert.equal(verifyAuditChain(clean), true);
  assert.equal(verifyAuditChain([]), true);

  // 1. Mutate entry_hash
  const tamperHash = clean.map((r) => ({ ...r }));
  tamperHash[1].entry_hash = '0'.repeat(64);
  assert.equal(verifyAuditChain(tamperHash), false);

  // 2. Mutate prev_entry_hash
  const tamperPrev = clean.map((r) => ({ ...r }));
  tamperPrev[2].prev_entry_hash = 'f'.repeat(64);
  assert.equal(verifyAuditChain(tamperPrev), false);

  // 3. Mutate seq
  const tamperSeq = clean.map((r) => ({ ...r }));
  tamperSeq[1].seq = 99;
  assert.equal(verifyAuditChain(tamperSeq), false);

  // 4. Mutate status / args_sha256
  const tamperStatus = clean.map((r) => ({ ...r }));
  tamperStatus[3].status = 'allowed';
  assert.equal(verifyAuditChain(tamperStatus), false);

  const tamperArgs = clean.map((r) => ({ ...r }));
  tamperArgs[0].args_sha256 = 'a'.repeat(64);
  assert.equal(verifyAuditChain(tamperArgs), false);

  // 5. Delete middle record (seq gap + broken chain)
  assert.equal(verifyAuditChain([clean[0], clean[2], clean[3]]), false);
});

void test('decl mcp CLI flags, .decl/.schema.json preload, --pin verification, and scripted sessions', () => {
  const cliPath = resolve(root, 'decl-ts/src/cli.ts');
  const pkgVer = (JSON.parse(readFileSync(resolve(root, 'decl-ts/package.json'), 'utf8')) as { version: string }).version;

  // --version and --help
  const verRes = spawnSync(process.execPath, [cliPath, 'mcp', '--version'], {
    cwd: root,
    encoding: 'utf8',
  });
  assert.equal(verRes.status, 0);
  assert.equal(verRes.stdout.trim(), `decl-mcp ${pkgVer}`);

  const helpRes = spawnSync(process.execPath, [cliPath, 'mcp', '--help'], {
    cwd: root,
    encoding: 'utf8',
  });
  assert.equal(helpRes.status, 0);
  assert.equal(helpRes.stdout.includes('decl mcp'), true);

  // --pin mismatch fails startup cleanly with exit 1
  const badPinRes = spawnSync(
    process.execPath,
    [cliPath, 'mcp', '--model', 'fabric=tests/mcp/fabric.ir.json', '--pin', 'fabric=' + '0'.repeat(64)],
    { cwd: root, encoding: 'utf8' },
  );
  assert.equal(badPinRes.status, 1);
  assert.equal(badPinRes.stderr.includes('AUTH_HASH_MISMATCH'), true);

  // Preload both a `.decl` source file and a `.schema.json` file over stdio
  const scratch = mkdtempSync(join(tmpdir(), 'decl-mcp-cli-'));
  try {
    const declFile = join(scratch, 'port.decl');
    writeFileSync(
      declFile,
      [
        'type Port = {',
        '    id: string',
        '    speed: int',
        '    assert speed_range: speed >= 1 && speed <= 100',
        '}',
        'type Summary = { id: string, doubled: int }',
        'input port: Port',
        'export output summary: Summary = { id: port.id, doubled: port.speed * 2 }',
        '',
      ].join('\n'),
    );
    const schemaFile = join(scratch, 'quota.schema.json');
    writeFileSync(
      schemaFile,
      JSON.stringify({
        $schema: 'https://json-schema.org/draft/2020-12/schema',
        type: 'object',
        properties: { limit: { type: 'integer', minimum: 1 } },
        required: ['limit'],
        additionalProperties: false,
      }),
    );

    const stdinLines = [
      JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'tools/call',
        params: {
          name: 'model_evaluate',
          arguments: { model_id: 'port', inputs: { port: { id: 'p0', speed: 25 } } },
        },
      }),
      JSON.stringify({
        jsonrpc: '2.0',
        id: 2,
        method: 'tools/call',
        params: {
          name: 'model_validate',
          arguments: { model_id: 'quota', value: { limit: 0 } },
        },
      }),
    ].join('\n') + '\n';

    const mixedRes = spawnSync(
      process.execPath,
      [cliPath, 'mcp', '--model', declFile, '--model', schemaFile],
      { cwd: root, encoding: 'utf8', input: stdinLines },
    );
    assert.equal(mixedRes.status, 0, mixedRes.stderr);
    const lines = mixedRes.stdout.trimEnd().split('\n').map((l) => JSON.parse(l));
    assert.equal(lines.length, 2);
    assert.equal(lines[0].result.structuredContent.ok, true);
    assert.equal(lines[0].result.structuredContent.outputs.summary.doubled, 50);
    assert.equal(lines[1].result.structuredContent.ok, false);
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }

  // Byte-for-byte replay of scripted corpus sessions
  for (const sessionFile of [
    'tests/mcp/sessions/repair_loop.json',
    'tests/mcp/sessions/authority_gate.json',
  ]) {
    const spec = JSON.parse(readFileSync(resolve(root, sessionFile), 'utf8')) as McpSessionSpec;
    const res = spawnSync(process.execPath, [cliPath, ...spec.args], {
      cwd: root,
      encoding: 'utf8',
      input: `${spec.stdin_lines.join('\n')}\n`,
    });
    assert.equal(res.status, spec.expected_exit, `${spec.name}: stderr=${res.stderr}`);
    const actualLines = res.stdout === '' ? [] : res.stdout.trimEnd().split('\n');
    const expectedLines = spec.expected_stdout_lines.map((l) => l.replaceAll('<version>', pkgVer));
    assert.deepEqual(actualLines, expectedLines, `${spec.name} stdout mismatch`);
  }
});
