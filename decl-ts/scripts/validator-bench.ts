/**
 * Stage 2 validator benchmark driver (same workloads as Rust/Python drivers).
 *
 * Uses `decl-lang/core` with zero parser/WASM initialization.
 */
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import type * as CoreNs from '../src/core.ts';

const repo = resolve(process.env.DECL_BENCH_REPO ?? '.');
const core = (await import(pathToFileURL(join(repo, 'decl-ts/src/core.ts')).href)) as typeof CoreNs;
const { Assert, Diagnostic, Type, TypeCompiler, When, std, tpl } = core;

type BenchConfig = {
  sizes: number[];
  warmups: number;
  samples: number;
};

type BenchRow = {
  suite: string;
  mode: string;
  size: number;
  items: number;
  samples_ms: number[];
  median_ms: number;
  per_item_us: number;
  items_per_sec: number;
};

function buildMoltarSchema(open: boolean): CoreNs.CompiledSchema {
  const endpoint = Type.Union([
    Type.Object(
      {
        kind: Type.Literal('http'),
        port: Type.Integer({ minimum: 1, maximum: 65535 }),
      },
      { name: open ? 'HttpOpen' : 'HttpStrict', additionalProperties: open },
    ),
    Type.Object(
      {
        kind: Type.Literal('grpc'),
        socket: Type.String({ pattern: '^[a-z0-9_./-]+$' }),
      },
      { name: open ? 'GrpcOpen' : 'GrpcStrict', additionalProperties: open },
    ),
  ]);
  const deeplyNested = Type.Object(
    {
      foo: Type.String(),
      num: Type.Number(),
      bool: Type.Boolean(),
      tags: Type.Array(Type.String(), { minItems: 1 }),
      endpoint,
    },
    { name: open ? 'DeepOpen' : 'DeepStrict', additionalProperties: open },
  );
  const fixture = Type.Object(
    {
      number: Type.Number(),
      negNumber: Type.Number(),
      maxNumber: Type.Number(),
      string: Type.String(),
      longString: Type.String(),
      boolean: Type.Boolean(),
      deeplyNested,
    },
    { name: open ? 'FixtureOpen' : 'FixtureStrict', additionalProperties: open },
  );
  return TypeCompiler.compile(fixture);
}

function buildServiceGraphSchema(): CoreNs.CompiledSchema {
  const linkRef = Type.RefType('Link');
  const unusedWarn = Diagnostic('unused_service', [{ name: 'host', type: Type.String() }], {
    severity: 'warn',
    message: ({ host }) => tpl`service ${host} has zero inbound links`,
  });
  const service = Type.Object(
    {
      host: Type.String(),
      port: Type.Integer({ minimum: 1, maximum: 65535 }),
      tls: Type.Default(Type.Boolean(), false),
    },
    ($) => ({
      derived: {
        url: [
          Type.String(),
          $.tls.ifThenElse(tpl`https://${$.host}:${$.port}`, tpl`http://${$.host}:${$.port}`),
        ],
      },
      asserts: [
        Assert('referenced', std.array.count(core.ctx.referrers(linkRef, 'target')).ge(1), {
          diag: unusedWarn($.host),
        }),
      ],
      when: [
        When($.tls.eq(true), [
          Assert('tls_port', $.port.ne(80), {
            message: 'TLS service must not listen on plaintext port 80',
          }),
        ]),
      ],
    }),
    { name: 'Service' },
  );
  const link = Type.Object(
    {
      source: Type.Ref(service),
      target: Type.Ref(service),
    },
    ($) => ({
      asserts: [Assert('no_self_loop', $.source.ne($.target), { message: 'self-loop disallowed' })],
    }),
    { name: 'Link' },
  );
  const topology = Type.Object(
    {
      services: Type.Map(Type.String(), service),
      links: Type.Array(link),
    },
    { name: 'Topology' },
  );
  return TypeCompiler.compile({ diagnostics: [unusedWarn], root: topology });
}

function makeMoltarItems(count: number, extra: boolean, bad: boolean): unknown[] {
  const items: unknown[] = [];
  for (let i = 0; i < count; i++) {
    const endpoint =
      i % 2 === 0
        ? { kind: 'http', port: 8000 + (i % 1000) }
        : { kind: 'grpc', socket: `unix/svc-${i}.sock` };
    const deep: Record<string, unknown> = {
      foo: `bar-${i}`,
      num: bad ? `bad-${i}` : 0.5 + (i % 5) * 0.25,
      bool: i % 2 === 0,
      tags: ['prod', `tier-${i % 4}`],
      endpoint,
    };
    if (extra) deep.extraNested = i + 1;
    const item: Record<string, unknown> = {
      number: 1.25 + (i % 7) * 0.25,
      negNumber: -3.5 - (i % 3) * 0.5,
      maxNumber: 99.75,
      string: `alpha-${i}`,
      longString: 'omega-long-payload-value',
      boolean: i % 3 !== 0,
      deeplyNested: deep,
    };
    if (extra) item.extraRoot = `keep-${i}`;
    items.push(item);
  }
  return items;
}

function makeServiceGraphItems(count: number): {
  docs: unknown[];
  expectedOk: number;
  expectedWarnings: number;
} {
  const docs: unknown[] = [];
  let expectedOk = 0;
  let expectedWarnings = 0;
  for (let i = 0; i < count; i++) {
    const kind = i % 4;
    if (kind === 0) {
      expectedOk++;
      docs.push({
        services: {
          api: { host: `api-${i}.local`, port: 8443, tls: true },
          auth: { host: `auth-${i}.local`, port: 8444, tls: true },
          db: { host: `db-${i}.local`, port: 5432 },
        },
        links: [
          { source: '$.services["api"]', target: '$.services["auth"]' },
          { source: '$.services["auth"]', target: '$.services["db"]' },
          { source: '$.services["db"]', target: '$.services["api"]' },
        ],
      });
    } else if (kind === 1) {
      expectedOk++;
      expectedWarnings++;
      docs.push({
        services: {
          api: { host: `api-${i}.local`, port: 8080 },
          db: { host: `db-${i}.local`, port: 5432 },
        },
        links: [{ source: '$.services["api"]', target: '$.services["db"]' }],
      });
    } else if (kind === 2) {
      docs.push({
        services: {
          api: { host: `api-${i}.local`, port: 80, tls: true },
          db: { host: `db-${i}.local`, port: 5432 },
        },
        links: [
          { source: '$.services["api"]', target: '$.services["db"]' },
          { source: '$.services["db"]', target: '$.services["api"]' },
        ],
      });
    } else {
      expectedOk++;
      docs.push({
        services: {
          api: { host: `api-${i}.local`, port: 8080 },
          db: { host: `db-${i}.local`, port: 5432 },
        },
        links: [
          { source: '$.services["api"]', target: '$.services["db"]' },
          { source: '$.services["db"]', target: '$.services["api"]' },
          { source: '$.services["api"]', target: '$.services["db"]' },
        ],
      });
    }
  }
  return { docs, expectedOk, expectedWarnings };
}

function measure(
  suite: string,
  mode: string,
  size: number,
  items: number,
  warmups: number,
  samples: number,
  fn: () => void,
): BenchRow {
  const times: number[] = [];
  for (let i = 0; i < warmups + samples; i++) {
    const start = performance.now();
    fn();
    const elapsed = performance.now() - start;
    if (i >= warmups) times.push(elapsed);
  }
  const sorted = [...times].sort((a, b) => a - b);
  const medianMs = sorted[Math.floor(sorted.length / 2)];
  return {
    suite,
    mode,
    size,
    items,
    samples_ms: times,
    median_ms: medianMs,
    per_item_us: (medianMs * 1000) / items,
    items_per_sec: (items * 1000) / medianMs,
  };
}

const configPath = process.argv[2] ?? join(repo, 'tests/benchmarks/validator.json');
const config = JSON.parse(readFileSync(configPath, 'utf8')) as BenchConfig;

const loose = buildMoltarSchema(true);
const strict = buildMoltarSchema(false);
const sg = buildServiceGraphSchema();
assert.equal(loose.isPureStructural, true, 'loose schema must be pure structural');
assert.equal(strict.isPureStructural, true, 'strict schema must be pure structural');
assert.equal(sg.isPureStructural, false, 'service graph schema must use core engine');

const coreOpts: CoreNs.ParseOptions = { engineMode: 'core' };
const rows: BenchRow[] = [];

for (const size of config.sizes) {
  const validItems = makeMoltarItems(size, false, false);
  const extraItems = makeMoltarItems(size, true, false);
  const badItems = makeMoltarItems(size, false, true);

  rows.push(
    measure('moltar_structural', 'assert_loose', size, size, config.warmups, config.samples, () => {
      let ok = 0;
      for (const item of extraItems) if (loose.check(item)) ok++;
      assert.equal(ok, size);
    }),
  );
  rows.push(
    measure(
      'moltar_structural',
      'assert_strict',
      size,
      size,
      config.warmups,
      config.samples,
      () => {
        let ok = 0;
        for (const item of validItems) if (strict.check(item)) ok++;
        assert.equal(ok, size);
      },
    ),
  );
  rows.push(
    measure(
      'moltar_structural',
      'parse_open_auto',
      size,
      size,
      config.warmups,
      config.samples,
      () => {
        let ok = 0;
        for (const item of extraItems) {
          const r = loose.safeParse(item);
          if (r.ok) ok++;
        }
        assert.equal(ok, size);
      },
    ),
  );
  rows.push(
    measure(
      'moltar_structural',
      'parse_strict_auto',
      size,
      size,
      config.warmups,
      config.samples,
      () => {
        let ok = 0;
        for (const item of validItems) {
          const r = strict.safeParse(item);
          if (r.ok) ok++;
        }
        assert.equal(ok, size);
      },
    ),
  );
  rows.push(
    measure(
      'moltar_structural',
      'parse_strict_core',
      size,
      size,
      config.warmups,
      config.samples,
      () => {
        let ok = 0;
        for (const item of validItems) {
          const r = strict.safeParse(item, coreOpts);
          if (r.ok) ok++;
        }
        assert.equal(ok, size);
      },
    ),
  );
  rows.push(
    measure(
      'moltar_structural',
      'invalid_strict_auto',
      size,
      size,
      config.warmups,
      config.samples,
      () => {
        let bad = 0;
        for (const item of badItems) {
          const r = strict.safeParse(item);
          if (
            !r.ok &&
            r.issues[0]?.code === 'E4001' &&
            r.issues[0].decl_path === '$.deeplyNested.num'
          ) {
            bad++;
          }
        }
        assert.equal(bad, size);
      },
    ),
  );

  const sgItems = Math.min(size, 200);
  const { docs: sgDocs, expectedOk, expectedWarnings } = makeServiceGraphItems(sgItems);

  rows.push(
    measure(
      'service_graph',
      'cached_compile',
      size,
      sgItems,
      config.warmups,
      config.samples,
      () => {
        let ok = 0;
        let warns = 0;
        for (const doc of sgDocs) {
          const r = sg.safeParse(doc);
          if (r.ok) ok++;
          warns += r.warnings.length;
        }
        assert.equal(ok, expectedOk);
        assert.equal(warns, expectedWarnings);
      },
    ),
  );
  rows.push(
    measure(
      'service_graph',
      'uncached_compile',
      size,
      sgItems,
      config.warmups,
      config.samples,
      () => {
        let ok = 0;
        let warns = 0;
        for (const doc of sgDocs) {
          const compiled = buildServiceGraphSchema();
          const r = compiled.safeParse(doc);
          if (r.ok) ok++;
          warns += r.warnings.length;
        }
        assert.equal(ok, expectedOk);
        assert.equal(warns, expectedWarnings);
      },
    ),
  );
}

console.log(JSON.stringify(rows));
