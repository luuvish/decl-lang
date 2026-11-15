// Stage 2 schema, symbolic expressions, Draft 2020-12 JSON Schema, and dependency-graph
// conformance tests: corpus parity against tests/schema/expected.json plus TS-specific
// zero-WASM isolation, Static/StaticInput inference, 53-bit E5008 bounds, Standard Schema v1,
// and warm CompiledModel.programsCache reuse.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import {
  Assert,
  Diagnostic,
  When,
  ctx,
  std,
  Expr,
  SchemaError,
  Type,
  TypeCompiler,
  tpl,
  type QuantityValue,
  type RefPath,
  type SchemaIssue,
  type Static,
  type StaticInput,
} from '../src/core.ts';
import { root, runAll, type Answer } from '../scripts/schema-corpus.ts';
import { check, total } from './common/check.ts';

type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

function assertType<T extends true>(proof: T): boolean {
  return proof;
}

const { cases, answers } = await runAll();
const expected: Answer[] = JSON.parse(readFileSync(join(root, 'tests/schema/expected.json'), 'utf8'));

console.log('== schema: the corpus against tests/schema/expected.json ==');
check(
  'every case answered',
  answers.length === expected.length,
  `${answers.length} of ${expected.length}`,
);
for (let i = 0; i < Math.min(answers.length, expected.length); i++) {
  const got = JSON.parse(JSON.stringify(answers[i]));
  const same =
    isDeepStrictEqual(got, expected[i]) && JSON.stringify(got) === JSON.stringify(expected[i]);
  check(
    cases[i].name,
    same,
    same
      ? ''
      : `\n       expected ${JSON.stringify(expected[i])}\n       got      ${JSON.stringify(got)}`,
  );
}

console.log('== schema: parser/WASM isolation ==');
for (const rel of ['decl-ts/src/core-model.ts', 'decl-ts/src/schema.ts', 'decl-ts/src/json-schema.ts']) {
  const src = readFileSync(join(root, rel), 'utf8');
  const hasParserImport =
    /\bfrom\s+['"][^'"]*(?:parse\.ts|web-tree-sitter)['"]/.test(src) ||
    /\bimport\s*\([^)]*(?:parse\.ts|web-tree-sitter)/.test(src) ||
    /\binitParser\s*\(/.test(src);
  check(`${rel} has no parser/WASM import`, !hasParserImport);
}

const zeroWasmScript = [
  "import { Type, TypeCompiler, toJsonSchema, fromJsonSchema } from './decl-ts/src/core.ts';",
  "const S = Type.Object({ name: Type.String(), count: Type.Integer({ minimum: 1 }) }, { name: 'Pkg' });",
  'const compiled = TypeCompiler.compile(S);',
  "const val = compiled.parse({ name: 'decl', count: 3 });",
  "const js = toJsonSchema(compiled, { lossPolicy: 'embed' });",
  'const back = fromJsonSchema(js.schema);',
  "if (val.count === 3 && back.model.evaluate({ inputs: { __value: { kind: 'json', text: '{\"name\":\"decl\",\"count\":3}' } }, outputs: ['__value'] }).ok) console.log('ZERO_WASM_OK');",
].join(' ');
const zeroWasmOut = execFileSync(process.execPath, ['--input-type=module', '-e', zeroWasmScript], {
  cwd: root,
  encoding: 'utf8',
}).trim();
check('decl-ts/src/core.ts executes schemas without initParser()', zeroWasmOut === 'ZERO_WASM_OK');

console.log('== schema: Static and StaticInput type inference ==');
const NodeSchema = Type.Object({ label: Type.String() }, { name: 'Node' });
const TypedSample = Type.Object(
  {
    req: Type.String(),
    opt: Type.Optional(Type.Number()),
    dflt: Type.Default(Type.Boolean(), true),
    nullable: Type.Nullable(Type.String()),
    big: Type.BigInt(),
    refName: Type.Ref('Node'),
    refNode: Type.Ref(NodeSchema),
    dur: Type.Quantity('Time'),
  },
  ($) => ({
    derived: {
      summary: [Type.String(), tpl`${$.req}:${$.dflt}`],
    },
    hidden: {
      _secret: Expr.str('hidden'),
    },
  }),
  { name: 'TypedSample' },
);

type ActualIn = StaticInput<typeof TypedSample>;
type ActualOut = Static<typeof TypedSample>;
type NodeOut = Static<typeof NodeSchema>;

type ExpectedIn = {
  req: string;
  nullable: string | null;
  big: bigint;
  refName: RefPath<'Node'>;
  refNode: RefPath<NodeOut>;
  dur: QuantityValue;
  opt?: number | undefined;
  dflt?: boolean | undefined;
};

type ExpectedOut = {
  req: string;
  dflt: boolean;
  nullable: string | null;
  big: bigint;
  refName: RefPath<'Node'>;
  refNode: RefPath<NodeOut>;
  dur: QuantityValue;
  opt?: number;
  readonly summary: string;
};

const TypedSampleContainer = Type.Object(
  {
    nodes: Type.Array(NodeSchema),
    sample: TypedSample,
  },
  { name: 'TypedSampleContainer' },
);
const compiledTyped = TypeCompiler.compile({
  types: { Node: NodeSchema, TypedSample },
  root: TypedSampleContainer,
});
const sampleRes = compiledTyped.safeParse({
  nodes: [{ label: 'n0' }],
  sample: {
    req: 'ok',
    nullable: null,
    big: 9007199254740993n,
    refName: '$.nodes[0]',
    refNode: '$.nodes[0]',
    dur: { value: 250, unit: 'ms' },
  },
});

check(
  'StaticInput infers Optional, Default, Nullable, BigInt, Ref, Quantity and omits derived/hidden',
  assertType<Equal<ActualIn, ExpectedIn>>(true),
);
check(
  'Static infers Optional optional, Default required, readonly derived, and omits hidden',
  assertType<Equal<ActualOut, ExpectedOut>>(true) &&
    sampleRes.ok &&
    sampleRes.value.sample.summary === 'ok:true' &&
    !('_secret' in sampleRes.value.sample),
);

console.log('== schema: JS 53-bit integer overflow guard (E5008) ==');
const UnboundedInt = TypeCompiler.compile(
  Type.Object({ n: Type.Integer() }, { name: 'UnboundedInt' }),
);
check('UnboundedInt uses pure structural fast path', UnboundedInt.isPureStructural);
const autoOverflow = UnboundedInt.safeParseJson('{"n":9007199254740993}', { engineMode: 'auto' });
const coreOverflow = UnboundedInt.safeParseJson('{"n":9007199254740993}', { engineMode: 'core' });
check(
  'UnboundedInt rejects > 2^53 - 1 with E5008 in both auto and core identically',
  !autoOverflow.ok &&
    !coreOverflow.ok &&
    autoOverflow.issues[0]?.code === 'E5008' &&
    JSON.stringify(autoOverflow.issues) === JSON.stringify(coreOverflow.issues),
);

const ExactBigInt = TypeCompiler.compile(Type.Object({ n: Type.BigInt() }, { name: 'ExactBigInt' }));
const bigParsed = ExactBigInt.safeParseJson('{"n":9007199254740993}');
check(
  'Type.BigInt preserves 9007199254740993n as JS bigint',
  bigParsed.ok && typeof bigParsed.value.n === 'bigint' && bigParsed.value.n === 9007199254740993n,
);

console.log('== schema: Standard Schema v1 and warning sideband ==');
const SoftWarn = Diagnostic('soft_warn', [{ name: 'tag', type: Type.String() }], {
  severity: 'warn',
  message: ({ tag }) => tpl`tag ${tag} triggered soft warning`,
});
const StdCheck = TypeCompiler.compile({
  diagnostics: [SoftWarn],
  root: Type.Object(
    {
      port: Type.Integer({ minimum: 1, maximum: 65535 }),
      tag: Type.String(),
    },
    ($) => ({
      asserts: [
        Assert('no_legacy', $.tag.ne('legacy'), { diag: SoftWarn($.tag) }),
        Assert('nonzero_tag', $.tag.ne(''), { message: 'tag must be non-empty' }),
      ],
    }),
    { name: 'StdCheck' },
  ),
});

check(
  '~standard exposes version 1 and vendor decl-lang',
  StdCheck['~standard'].version === 1 && StdCheck['~standard'].vendor === 'decl-lang',
);
const stdOk = StdCheck['~standard'].validate({ port: 8080, tag: 'legacy' });
check(
  '~standard.validate succeeds on non-fatal warnings by default',
  !stdOk.issues && stdOk.value.port === 8080,
);
const stdErr = StdCheck['~standard'].validate({ port: 8080, tag: '' });
check(
  '~standard.validate fails on root blocking assert without nested path',
  Boolean(stdErr.issues && stdErr.issues.length === 1 && stdErr.issues[0].path === undefined),
);
const stdFieldErr = StdCheck['~standard'].validate({ port: 0, tag: 'ok' });
check(
  '~standard.validate reports structured field path on nested mismatch',
  Boolean(
    stdFieldErr.issues &&
      stdFieldErr.issues.length === 1 &&
      isDeepStrictEqual(stdFieldErr.issues[0].path, ['port']),
  ),
);

const seenWarnings: SchemaIssue[] = [];
const stdStrict = StdCheck.withStandardOptions({
  failOnWarn: true,
  onWarnings: (ws) => seenWarnings.push(...ws),
});
const stdStrictRes = stdStrict['~standard'].validate({ port: 8080, tag: 'legacy' });
check(
  'withStandardOptions({ failOnWarn: true, onWarnings }) delivers warnings and blocks',
  seenWarnings.length === 1 &&
    seenWarnings[0].code === 'W6001' &&
    Boolean(stdStrictRes.issues && stdStrictRes.issues[0].message.includes('soft warning')),
);

console.log('== schema: CompiledModel.programsCache reuse ==');
const CacheCheck = TypeCompiler.compile(
  Type.Object(
    {
      port: Type.Integer({ minimum: 1, maximum: 65535 }),
      tag: Type.String(),
    },
    ($) => ({
      asserts: [Assert('nonzero_tag', $.tag.ne(''), { message: 'tag must be non-empty' })],
    }),
    { name: 'CacheCheck' },
  ),
);
check(
  'programsCache is empty before first evaluation',
  CacheCheck.model().programsCache.compiled === 0 &&
    CacheCheck.model().programsCache.compiledSchemas === 0,
);
CacheCheck.safeParse({ port: 8080, tag: 'v1' });
check(
  'auto mode handles assert schemas without populating CompiledModel.programsCache',
  CacheCheck.model().programsCache.compiled === 0 &&
    CacheCheck.model().programsCache.compiledSchemas === 0,
);
CacheCheck.safeParse({ port: 8080, tag: 'v1' }, { engineMode: 'core' });
const compiledAfterFirst = CacheCheck.model().programsCache.compiled;
const schemasAfterFirst = CacheCheck.model().programsCache.compiledSchemas;
CacheCheck.safeParse({ port: 9090, tag: 'v2' }, { engineMode: 'core' });
const compiledAfterSecond = CacheCheck.model().programsCache.compiled;
const schemasAfterSecond = CacheCheck.model().programsCache.compiledSchemas;
CacheCheck.safeParse({ port: 7070, tag: 'v3' }, { engineMode: 'core' });
const compiledAfterThird = CacheCheck.model().programsCache.compiled;
const schemasAfterThird = CacheCheck.model().programsCache.compiledSchemas;
check(
  'programsCache populates on first run and reuses cached Programs',
  compiledAfterFirst > 0 &&
    schemasAfterFirst > 0 &&
    compiledAfterSecond === compiledAfterFirst &&
    compiledAfterThird === compiledAfterFirst &&
    schemasAfterSecond === schemasAfterFirst &&
    schemasAfterThird === schemasAfterFirst,
);

console.log('== schema: CompiledSchema.check and assert ==');
const GuardSchema = TypeCompiler.compile(
  Type.Object(
    {
      name: Type.String(),
      opt: Type.Optional(Type.Integer()),
      big: Type.Optional(Type.BigInt()),
    },
    { name: 'GuardRec' },
  ),
);
const maybeOk: unknown = { name: 'alpha', opt: undefined, extra: undefined };
check('check accepts undefined optional and ignores undefined extra', GuardSchema.check(maybeOk));
if (GuardSchema.check(maybeOk)) {
  const _n: string = maybeOk.name;
  check('type guard narrowed unknown to object with string name', _n === 'alpha');
}
check(
  'check rejects > 2^53 - 1 bigint on unbounded Integer',
  !GuardSchema.check({ name: 'alpha', opt: 9007199254740992n }),
);
check(
  'check accepts > 2^53 - 1 bigint on Type.BigInt()',
  GuardSchema.check({ name: 'alpha', big: 9007199254740993n }),
);
let assertThrewE5008 = false;
try {
  GuardSchema.assert({ name: 'alpha', opt: 9007199254740992n });
} catch (err) {
  if (err instanceof SchemaError && err.issues.some((i) => i.code === 'E5008')) {
    assertThrewE5008 = true;
  }
}
check('assert throws SchemaError with E5008 on unsafe bigint', assertThrewE5008);

const EndpointUnion = TypeCompiler.compile(
  Type.Union([
    Type.Object(
      {
        kind: Type.Literal('http'),
        port: Type.Integer({ minimum: 1, maximum: 65535 }),
        trace: Type.Optional(Type.BigInt()),
      },
      { name: 'HttpArm' },
    ),
    Type.Object(
      {
        kind: Type.Literal('grpc'),
        socket: Type.String(),
      },
      { name: 'GrpcArm' },
    ),
  ]),
);
const unionSample = { kind: 'http', port: 8080, trace: 9007199254740993n };
const unionAuto = EndpointUnion.safeParse(unionSample, { engineMode: 'auto' });
const unionCore = EndpointUnion.safeParse(unionSample, { engineMode: 'core' });
check(
  'union object arm propagates int and bigint schemas identically under auto and core',
  unionAuto.ok &&
    unionCore.ok &&
    (unionCore.value as { trace?: unknown }).trace === 9007199254740993n &&
    (unionAuto.value as { port: number }).port === 8080 &&
    (unionCore.value as { port: number }).port === 8080,
);

// Relational Service Graph parity (Default, Derived/tpl, Ref, $referrers, Assert, When, Diagnostic)
const UnusedServiceDiag = Diagnostic(
  'unused_service',
  [{ name: 'name', type: Type.String() }],
  {
    severity: 'warn',
    message: ({ name }) => tpl`unused service ${name}`,
  },
);
const RelService = Type.Object(
  {
    host: Type.String({ pattern: '^[a-z0-9.-]+$' }),
    port: Type.Integer({ minimum: 1, maximum: 65535 }),
    tls: Type.Default(Type.Boolean(), false),
  },
  ($) => ({
    derived: {
      url: [Type.String(), tpl`http://${$.host}:${$.port}`],
    },
    asserts: [
      Assert('has_inbound', std.array.count(ctx.referrers('Link', 'to')).gt(0), {
        diag: UnusedServiceDiag(ctx.key),
      }),
    ],
    when: [
      When($.tls, [
        Assert('tls_port', $.port.ne(80), {
          message: 'tls service must not use port 80',
        }),
      ]),
    ],
  }),
  { name: 'Service' },
);
const RelLink = Type.Object(
  {
    from: Type.Ref(RelService),
    to: Type.Ref(RelService),
    weight: Type.Default(Type.Integer({ minimum: 1, maximum: 100 }), 1),
  },
  ($) => ({
    asserts: [
      Assert('no_self_loop', $.from.ne($.to), {
        message: 'self-loop disallowed',
      }),
    ],
  }),
  { name: 'Link' },
);
const RelTopology = Type.Object(
  {
    services: Type.Map(Type.String(), RelService),
    links: Type.Array(RelLink),
  },
  { name: 'Topology' },
);
const CompiledTopology = TypeCompiler.compile({
  diagnostics: [UnusedServiceDiag],
  root: RelTopology,
});
check('relational topology reports isPureStructural === false', !CompiledTopology.isPureStructural);

const validTopologyDoc = {
  services: {
    a: { host: 'api.local', port: 8080 },
    b: { host: 'db.local', port: 5432, tls: true },
  },
  links: [
    { from: '$.services["a"]', to: '$.services["b"]' },
    { from: '$.services["b"]', to: '$.services["a"]' },
  ],
};
const topoAuto = CompiledTopology.safeParse(validTopologyDoc, { engineMode: 'auto' });
const topoCore = CompiledTopology.safeParse(validTopologyDoc, { engineMode: 'core' });
const topoJsonAuto = CompiledTopology.safeParseJson(JSON.stringify(validTopologyDoc), {
  engineMode: 'auto',
});
check(
  'relational cyclic service graph matches between auto, safeParseJson, and core',
  topoAuto.ok &&
    topoCore.ok &&
    topoJsonAuto.ok &&
    topoAuto.issues.length === 0 &&
    topoAuto.warnings.length === 0 &&
    isDeepStrictEqual(topoAuto.value, topoCore.value) &&
    isDeepStrictEqual(topoJsonAuto.value, topoCore.value) &&
    (topoAuto.value as { services: Record<string, { url: string; tls: boolean }> }).services.a.url ===
      'http://api.local:8080' &&
    (topoAuto.value as { services: Record<string, { url: string; tls: boolean }> }).services.a.tls ===
      false &&
    CompiledTopology.check(validTopologyDoc, { engineMode: 'auto' }) &&
    CompiledTopology.check(validTopologyDoc, { engineMode: 'core' }),
);
CompiledTopology.assert(validTopologyDoc, { engineMode: 'auto' });
CompiledTopology.assert(validTopologyDoc, { engineMode: 'core' });

const warnTopologyDoc = {
  services: {
    a: { host: 'api.local', port: 8080 },
    b: { host: 'db.local', port: 5432 },
  },
  links: [{ from: '$.services["a"]', to: '$.services["b"]' }],
};
const warnAuto = CompiledTopology.safeParse(warnTopologyDoc, { engineMode: 'auto' });
const warnCore = CompiledTopology.safeParse(warnTopologyDoc, { engineMode: 'core' });
const strictTopo = CompiledTopology.withStandardOptions({ failOnWarn: true });
let strictAutoThrew = false;
try {
  strictTopo.assert(warnTopologyDoc, { engineMode: 'auto' });
} catch (err) {
  strictAutoThrew = err instanceof SchemaError;
}
check(
  'relational W6001 unused_service warning and failOnWarn match between auto and core',
  warnAuto.ok &&
    warnCore.ok &&
    warnAuto.warnings.length === 1 &&
    warnAuto.warnings[0]?.code === 'W6001' &&
    warnAuto.warnings[0]?.id === 'Service.has_inbound' &&
    isDeepStrictEqual(warnAuto.warnings, warnCore.warnings) &&
    !strictTopo.check(warnTopologyDoc, { engineMode: 'auto' }) &&
    !strictTopo.check(warnTopologyDoc, { engineMode: 'core' }) &&
    strictAutoThrew,
);

const issueSig = (list: readonly { code?: string; path: readonly PropertyKey[]; severity: string }[]) =>
  list.map((d) => `${d.code ?? ''}|${d.severity}|${d.path.map(String).join('.')}`);

const badRefTopology = {
  services: {
    a: { host: 'api.local', port: 8080 },
    b: { host: 'db.local', port: 5432 },
  },
  links: [
    { from: '$.services["ghost"]', to: '$.services["b"]' },
    { from: '$["services"]["a"]', to: '$.services["a"]' },
  ],
};
const danglingAuto = CompiledTopology.safeParse(badRefTopology, { engineMode: 'auto' });
const danglingCore = CompiledTopology.safeParse(badRefTopology, { engineMode: 'core' });
check(
  'relational E6002 dangling and non-canonical refs match auto vs core',
  !danglingAuto.ok &&
    !danglingCore.ok &&
    danglingAuto.issues.some((e) => e.code === 'E6002') &&
    isDeepStrictEqual(issueSig(danglingAuto.issues), issueSig(danglingCore.issues)),
);

const wrongTargetTopology = {
  services: {
    a: { host: 'api.local', port: 8080 },
    b: { host: 'db.local', port: 5432 },
  },
  links: [
    { from: '$.services["a"]', to: '$.links[0]' },
    { from: '$.services["b"]', to: '$.services["a"]' },
  ],
};
const wrongTgtAuto = CompiledTopology.safeParse(wrongTargetTopology, { engineMode: 'auto' });
const wrongTgtCore = CompiledTopology.safeParse(wrongTargetTopology, { engineMode: 'core' });
check(
  'relational E4001 wrong ref target type matches auto vs core',
  !wrongTgtAuto.ok &&
    !wrongTgtCore.ok &&
    wrongTgtAuto.issues.some((e) => e.code === 'E4001') &&
    isDeepStrictEqual(issueSig(wrongTgtAuto.issues), issueSig(wrongTgtCore.issues)),
);

const assertWhenTopology = {
  services: {
    a: { host: 'api.local', port: 80, tls: true },
  },
  links: [{ from: '$.services["a"]', to: '$.services["a"]' }],
};
const assertAuto = CompiledTopology.safeParse(assertWhenTopology, { engineMode: 'auto' });
const assertCore = CompiledTopology.safeParse(assertWhenTopology, { engineMode: 'core' });
check(
  'relational E6001 no_self_loop and When tls_port match auto vs core',
  !assertAuto.ok &&
    !assertCore.ok &&
    assertAuto.issues.filter((e) => e.code === 'E6001').length === 2 &&
    isDeepStrictEqual(issueSig(assertAuto.issues), issueSig(assertCore.issues)),
);

const derivedSuppliedTopology = {
  services: {
    a: { host: 'api.local', port: 8080, url: 'http://supplied:1' },
  },
  links: [],
};
const derivedSupAuto = CompiledTopology.safeParse(derivedSuppliedTopology, { engineMode: 'auto' });
const derivedSupCore = CompiledTopology.safeParse(derivedSuppliedTopology, { engineMode: 'core' });
check(
  'relational E4005 supplied derived member matches auto vs core',
  !derivedSupAuto.ok &&
    !derivedSupCore.ok &&
    derivedSupAuto.issues.some((e) => e.code === 'E4005') &&
    isDeepStrictEqual(issueSig(derivedSupAuto.issues), issueSig(derivedSupCore.issues)),
);

// Structural JIT & FastPlan edge cases: -0.0 -> +0.0, open record extras, undefined ignored, closed E4003
const NegZeroRec = TypeCompiler.compile(
  Type.Object({
    num: Type.Number(),
    lit: Type.Literal(0),
    rng: Type.Number({ minimum: -1, maximum: 1 }),
  }),
);
const nzInput = { num: -0, lit: -0, rng: -0 };
const nzAuto = NegZeroRec.safeParse(nzInput, { engineMode: 'auto' });
const nzCore = NegZeroRec.safeParse(nzInput, { engineMode: 'core' });
check(
  'structural JIT normalizes -0.0 to +0.0 across prim, literal, and range',
  nzAuto.ok &&
    nzCore.ok &&
    Object.is((nzAuto.value as { num: number }).num, 0) &&
    Object.is((nzAuto.value as { lit: number }).lit, 0) &&
    Object.is((nzAuto.value as { rng: number }).rng, 0) &&
    isDeepStrictEqual(nzAuto.value, nzCore.value),
);

const OpenUndefRec = TypeCompiler.compile(
  Type.Object(
    {
      req: Type.String(),
      opt: Type.Optional(Type.Integer()),
    },
    { additionalProperties: true },
  ),
);
const openInput = { req: 'ok', opt: undefined, extra: 42, skipped: undefined };
const openAuto = OpenUndefRec.safeParse(openInput, { engineMode: 'auto' });
const openCore = OpenUndefRec.safeParse(openInput, { engineMode: 'core' });
check(
  'structural JIT preserves open extras and drops undefined optional and extra keys',
  openAuto.ok &&
    openCore.ok &&
    !('opt' in (openAuto.value as object)) &&
    !('skipped' in (openAuto.value as object)) &&
    (openAuto.value as { extra?: unknown }).extra === 42 &&
    isDeepStrictEqual(openAuto.value, openCore.value),
);

const ClosedNestedRec = TypeCompiler.compile(
  Type.Object({
    a: Type.Integer(),
    nested: Type.Object({ ok: Type.String() }),
  }),
);
const closedBadInput = { a: 1, nested: { ok: 'yes', extraInner: 1 }, extraTop: 2 };
const closedAuto = ClosedNestedRec.safeParse(closedBadInput, { engineMode: 'auto' });
const closedCore = ClosedNestedRec.safeParse(closedBadInput, { engineMode: 'core' });
check(
  'structural JIT emits identical sorted E4003 unknown key issues vs core',
  !closedAuto.ok &&
    !closedCore.ok &&
    closedAuto.issues.filter((e) => e.code === 'E4003').length === 2 &&
    isDeepStrictEqual(issueSig(closedAuto.issues), issueSig(closedCore.issues)),
);

total();
