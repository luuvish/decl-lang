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
  Expr,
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
const compiledAfterFirst = CacheCheck.model().programsCache.compiled;
const schemasAfterFirst = CacheCheck.model().programsCache.compiledSchemas;
CacheCheck.safeParse({ port: 9090, tag: 'v2' });
const compiledAfterSecond = CacheCheck.model().programsCache.compiled;
const schemasAfterSecond = CacheCheck.model().programsCache.compiledSchemas;
CacheCheck.safeParse({ port: 7070, tag: 'v3' });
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

total();
