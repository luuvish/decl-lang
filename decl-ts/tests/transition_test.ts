// Stage 3 state transition, persistent identity, diff, invariant, trace, merge,
// zero-WASM isolation, incremental equivalence, and host adapter conformance tests.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import {
  Assert,
  Diagnostic,
  Expr,
  Transition,
  TransitionError,
  Type,
  When,
  ctx,
  jsonToCoreValue,
  parseTransitionIr,
  std,
  toGuard,
  toReducer,
  toSafeReducer,
  tpl,
  validateTransitionIr,
  wrapUpdater,
  type CompiledTransition,
  type RefPath,
  type Static,
  type TransitionResult,
} from '../src/core.ts';
import {
  buildTopologyTransitionContract,
  root,
  runAll,
  type Answer,
} from '../scripts/transition-corpus.ts';
import { check, total } from './common/check.ts';

type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

function assertType<T extends true>(proof: T): boolean {
  return proof;
}

function stableNormalize<T>(v: T): unknown {
  return JSON.parse(
    JSON.stringify(v, (_k, val) => (typeof val === 'bigint' ? `${val.toString()}n` : val)),
  );
}

console.log('== transition: shared parity corpus against tests/transition/expected.json ==');
const { cases, answers } = runAll();
const expected: Answer[] = JSON.parse(
  readFileSync(join(root, 'tests/transition/expected.json'), 'utf8'),
);

check(
  'every corpus case answered',
  answers.length === expected.length,
  `${answers.length} of ${expected.length}`,
);
for (let i = 0; i < Math.min(answers.length, expected.length); i++) {
  const got = JSON.parse(JSON.stringify(answers[i]));
  const same =
    isDeepStrictEqual(got, expected[i]) && JSON.stringify(got) === JSON.stringify(expected[i]);
  check(
    `corpus:${cases[i].name}`,
    same,
    same
      ? ''
      : `\n       expected ${JSON.stringify(expected[i])}\n       got      ${JSON.stringify(got)}`,
  );
}

for (const fixture of [
  'tests/transition/topology.transition.json',
  'tests/transition/router_ports.transition.json',
  'tests/transition/invariants_strict.transition.json',
]) {
  const raw = readFileSync(join(root, fixture), 'utf8');
  const parsed = parseTransitionIr(raw);
  const issues = parsed.ok && parsed.envelope ? validateTransitionIr(parsed.envelope) : parsed.diagnostics;
  check(`${fixture} parses and validates with 0 IR issues`, parsed.ok && issues.length === 0);
}

console.log('== transition: Transition.define <-> IR convergence & Static<...> typing ==');
const topoIrFromFile = readFileSync(join(root, 'tests/transition/topology.transition.json'), 'utf8').trim();
const topoBuiltIr = buildTopologyTransitionContract().serializeIr();
check(
  'buildTopologyTransitionContract().serializeIr() matches tests/transition/topology.transition.json',
  topoBuiltIr === topoIrFromFile,
);

const Port = Type.Integer({ minimum: 1, maximum: 65535, name: 'Port' });
const HighReplicas = Diagnostic('high_replicas', [{ name: 'replicas', type: Type.Integer() }], {
  severity: 'warn',
  message: ({ replicas }) => tpl`replica count ${replicas} exceeds 16`,
});

const LinkSchema = Type.Object(
  {
    id: Type.String(),
    source: Type.Ref('TypedService'),
    target: Type.Ref('TypedService'),
  },
  { name: 'TypedLink' },
);

const ServiceSchema = Type.Object(
  {
    id: Type.String(),
    host: Type.String(),
    port: Port,
    replicas: Type.Default(Type.Integer({ minimum: 1 }), 1),
    revision: Type.Default(Type.Integer({ minimum: 1 }), 1),
    quota_bytes: Type.Default(Type.BigInt(), 0n),
    load_factor: Type.Default(Type.Number(), 1.0),
  },
  ($) => ({
    derived: {
      endpoint: [Type.String(), tpl`${$.host}:${$.port}`],
      inbound_count: [Type.Integer(), std.array.count(ctx.referrers(LinkSchema, 'target'))],
    },
    asserts: [Assert('scaled', $.replicas.le(16), { diag: HighReplicas($.replicas) })],
  }),
  { name: 'TypedService' },
);

const TypedStateSchema = Type.Object(
  {
    services: Type.Array(ServiceSchema),
    links: Type.Array(LinkSchema),
  },
  { name: 'TypedTopology' },
);

const ScaleEventSchema = Type.Object(
  {
    type: Type.Literal('scale_service'),
    service_id: Type.String(),
    replicas: Type.Integer(),
  },
  { name: 'TypedScaleEvent' },
);

type TypedServiceOut = {
  id: string;
  host: string;
  port: number;
  replicas: number;
  revision: number;
  quota_bytes: bigint;
  load_factor: number;
  readonly endpoint: string;
  readonly inbound_count: number;
};

type TypedStateOut = {
  services: TypedServiceOut[];
  links: {
    id: string;
    source: RefPath<'TypedService'>;
    target: RefPath<'TypedService'>;
  }[];
};

type TypedEventOut = {
  type: 'scale_service';
  service_id: string;
  replicas: number;
};

const typedContract = Transition.define({
  name: 'TypedTopologyTransitions',
  state: TypedStateSchema,
  event: ScaleEventSchema,
  types: {
    Port,
    TypedService: ServiceSchema,
    TypedLink: LinkSchema,
    TypedTopology: TypedStateSchema,
    TypedScaleEvent: ScaleEventSchema,
  },
  diagnostics: [HighReplicas],
  identities: [
    Transition.identity(ServiceSchema, ['id']),
    Transition.identity(LinkSchema, ['id']),
  ],
  entityInvariants: [
    Transition.immutable(ServiceSchema, ['id'], { name: 'stable_id' }),
    Transition.monotonic(ServiceSchema, 'revision', 'non_decreasing', { name: 'rev_nondec' }),
  ],
  transitions: {
    scale_service: Transition.fn<Static<typeof TypedStateSchema>, Static<typeof ScaleEventSchema>>({
      tagField: 'type',
      tagValue: 'scale_service',
      event: ScaleEventSchema,
      preconditions: ({ event, before_entities }) => [
        Assert('exists', Expr.in(event.service_id, before_entities.TypedService)),
        Assert('pos', event.replicas.ge(1)),
      ],
      compute: ({ before, event }) =>
        Expr.with(before, {
          services: Expr.comp([{ iter: before.services, as: 's' }], (s) =>
            Expr.if(
              s.prop('id').eq(event.service_id),
              Expr.with(s, {
                replicas: event.replicas,
                revision: s.prop('revision').add(1),
              }),
              s,
            ),
          ),
        }),
    }),
  },
});

type ActualState = Static<typeof TypedStateSchema>;
type ActualEvent = Static<typeof ScaleEventSchema>;

check(
  'Static<State> and Static<Event> align with CompiledTransition<State, Event> & adapters',
  assertType<Equal<ActualState, TypedStateOut>>(true) &&
    assertType<Equal<ActualEvent, TypedEventOut>>(true) &&
    assertType<Equal<CompiledTransition<TypedStateOut, TypedEventOut>, typeof typedContract>>(true) &&
    assertType<Equal<ReturnType<typeof typedContract.apply>, TransitionResult<TypedStateOut>>>(
      true,
    ) &&
    assertType<Equal<ReturnType<typeof typedContract.check>, TransitionResult<TypedStateOut>>>(
      true,
    ) &&
    assertType<
      Equal<
        ReturnType<typeof typedContract.toReducer>,
        (state: TypedStateOut, event: TypedEventOut) => TypedStateOut
      >
    >(true) &&
    assertType<
      Equal<
        ReturnType<typeof typedContract.toSafeReducer>,
        (state: TypedStateOut, event: TypedEventOut) => TransitionResult<TypedStateOut>
      >
    >(true),
);

const typedBefore = {
  services: [
    {
      id: 'gw',
      host: 'gw.internal',
      port: 8080,
      replicas: 2,
      revision: 1,
      quota_bytes: 1024n,
      load_factor: 1.0,
    },
    {
      id: 'auth',
      host: 'auth.internal',
      port: 9000,
      replicas: 2,
      revision: 1,
      quota_bytes: 9007199254740993n,
      load_factor: 6.0,
    },
  ],
  links: [{ id: 'lnk-1', source: '$.services[0]', target: '$.services[1]' }],
};

const typedApplied = typedContract.apply(typedBefore as unknown as TypedStateOut, {
  type: 'scale_service',
  service_id: 'auth',
  replicas: 4,
});
check(
  'Transition.define apply returns JS bigint on Type.BigInt fields and computes derived views',
  typedApplied.ok &&
    typeof typedApplied.afterState?.services[0]?.quota_bytes === 'bigint' &&
    typedApplied.afterState.services[0].quota_bytes === 1024n &&
    typeof typedApplied.afterState?.services[1]?.quota_bytes === 'bigint' &&
    typedApplied.afterState.services[1].quota_bytes === 9007199254740993n &&
    typedApplied.afterState.services[1].endpoint === 'auth.internal:9000' &&
    typedApplied.afterState.services[1].inbound_count === 1,
);

const overflowIntCore = jsonToCoreValue(
  '{"services":[{"id":"gw","host":"gw.internal","port":8080,"replicas":9007199254740993,"revision":1,"quota_bytes":1024,"load_factor":1.0}],"links":[]}',
);
const overflowRes = typedContract.validateState(overflowIntCore as unknown as TypedStateOut);
check(
  'Transition.define validateState enforces E5008 on > 2^53 - 1 for Type.Integer()',
  !overflowRes.ok && overflowRes.errors.some((e) => e.code === 'E5008'),
);

console.log('== transition: zero-parser / zero-WASM isolation ==');
const transitionSrc = readFileSync(join(root, 'decl-ts/src/transition.ts'), 'utf8');
const hasDisallowedImport =
  /\bfrom\s+['"][^'"]*(?:parse\.ts|web-tree-sitter|node:)[^'"]*['"]/.test(transitionSrc) ||
  /\bimport\s*\([^)]*(?:parse\.ts|web-tree-sitter|node:)/.test(transitionSrc) ||
  /\binitParser\s*\(/.test(transitionSrc);
check('decl-ts/src/transition.ts has no parser/WASM or node:* imports', !hasDisallowedImport);

const zeroWasmTransitionScript = [
  "import { Assert, Expr, Transition, Type, stateHash } from './decl-ts/src/core.ts';",
  "const Counter = Type.Object({ id: Type.String(), count: Type.Integer({ minimum: 0 }) }, { name: 'Counter' });",
  "const State = Type.Object({ items: Type.Array(Counter) }, { name: 'CounterState' });",
  "const Ev = Type.Object({ type: Type.Literal('inc'), id: Type.String() }, { name: 'IncEv' });",
  'const compiled = Transition.define({',
  "  name: 'ZeroWasmCounter',",
  '  state: State,',
  '  event: Ev,',
  '  types: { Counter, CounterState: State, IncEv: Ev },',
  "  identities: [Transition.identity(Counter, ['id'])],",
  "  entityInvariants: [Transition.monotonic(Counter, 'count', 'non_decreasing')],",
  '  transitions: {',
  '    inc: Transition.fn({',
  "      tagField: 'type',",
  "      tagValue: 'inc',",
  '      event: Ev,',
  '      compute: ({ before, event }) =>',
  '        Expr.with(before, {',
  "          items: Expr.comp([{ iter: before.items, as: 'c' }], (c) =>",
  "            Expr.if(c.prop('id').eq(event.id), Expr.with(c, { count: c.prop('count').add(1) }), c),",
  '          ),',
  '        }),',
  '    }),',
  '  },',
  '});',
  "const s0 = { items: [{ id: 'a', count: 1 }] };",
  "const applied = compiled.apply(s0, { type: 'inc', id: 'a' });",
  "const checked = compiled.check(s0, { type: 'inc', id: 'a' }, applied.afterState);",
  'const h0 = stateHash(s0, compiled);',
  'const h1 = stateHash(applied.afterState, compiled);',
  "if (applied.ok && checked.ok && applied.afterState.items[0].count === 2 && /^[0-9a-f]{64}$/.test(h0) && h0 !== h1) console.log('TRANSITION_ZERO_WASM_OK');",
].join('\n');
const zeroWasmOut = execFileSync(
  process.execPath,
  ['--input-type=module', '-e', zeroWasmTransitionScript],
  { cwd: root, encoding: 'utf8' },
).trim();
check(
  'decl-ts/src/core.ts executes Transition.define, apply, check, stateHash without initParser()',
  zeroWasmOut === 'TRANSITION_ZERO_WASM_OK',
);

console.log('== transition: 50-entity incremental: true === incremental: false equivalence ==');
const Edge50 = Type.Object(
  {
    id: Type.String(),
    source: Type.Ref('Node50'),
    target: Type.Ref('Node50'),
  },
  { name: 'Edge50' },
);
const Node50 = Type.Object(
  {
    id: Type.String(),
    seq: Type.Integer({ minimum: 0 }),
    active: Type.Boolean(),
  },
  () => ({
    derived: {
      inbound_count: [Type.Integer(), std.array.count(ctx.referrers(Edge50, 'target'))],
    },
  }),
  { name: 'Node50' },
);
const Graph50 = Type.Object(
  {
    nodes: Type.Array(Node50),
    edges: Type.Array(Edge50),
  },
  { name: 'Graph50' },
);
const BumpNodeEv = Type.Object(
  { type: Type.Literal('bump_node'), node_id: Type.String(), delta: Type.Integer() },
  { name: 'BumpNodeEv' },
);
const RetargetEdgeEv = Type.Object(
  { type: Type.Literal('retarget_edge'), edge_id: Type.String(), new_target: Type.String() },
  { name: 'RetargetEdgeEv' },
);
const Graph50Ev = Type.Union([BumpNodeEv, RetargetEdgeEv], { name: 'Graph50Ev' });

const graph50Contract = Transition.define({
  name: 'Graph50Transitions',
  state: Graph50,
  event: Graph50Ev,
  types: { Node50, Edge50, Graph50, BumpNodeEv, RetargetEdgeEv, Graph50Ev },
  identities: [
    Transition.identity(Node50, ['id']),
    Transition.identity(Edge50, ['id']),
  ],
  entityInvariants: [
    Transition.immutable(Node50, ['id'], { name: 'stable_id' }),
    Transition.monotonic(Node50, 'seq', 'non_decreasing', { name: 'nondec_seq' }),
    Transition.onMatched(
      Node50,
      ({ moved, before_entity, after_entity }) => [
        When(moved, [Assert('active_on_move', after_entity.active)]),
        Assert(
          'active_keeps_inbound',
          Expr.not(after_entity.active).or(after_entity.inbound_count.ge(before_entity.inbound_count)),
        ),
      ],
      { name: 'node_matched_rules' },
    ),
  ],
  transitions: {
    bump_node: Transition.fn({
      tagField: 'type',
      tagValue: 'bump_node',
      event: BumpNodeEv,
      preconditions: ({ event }) => [Assert('pos_delta', event.delta.ge(0))],
      compute: ({ before, event }) =>
        Expr.with(before, {
          nodes: Expr.comp([{ iter: before.nodes, as: 'n' }], (n) =>
            Expr.if(
              n.prop('id').eq(event.node_id),
              Expr.with(n, { seq: n.prop('seq').add(event.delta) }),
              n,
            ),
          ),
        }),
    }),
    retarget_edge: Transition.fn({
      tagField: 'type',
      tagValue: 'retarget_edge',
      event: RetargetEdgeEv,
      compute: ({ before, event }) =>
        Expr.with(before, {
          edges: Expr.comp([{ iter: before.edges, as: 'e' }], (e) =>
            Expr.if(
              e.prop('id').eq(event.edge_id),
              Expr.with(e, { target: event.new_target }),
              e,
            ),
          ),
        }),
    }),
  },
});

const nodes50Init = Array.from({ length: 50 }, (_, i) => ({
  id: `n${String(i).padStart(2, '0')}`,
  seq: i,
  active: true,
}));
const edges50Init = Array.from({ length: 25 }, (_, i) => ({
  id: `e${String(i).padStart(2, '0')}`,
  source: `$.nodes[${i}]`,
  target: `$.nodes[${i + 1}]`,
}));
const g50State = { nodes: nodes50Init, edges: edges50Init };

const stutterInc = graph50Contract.checkInvariants(g50State as any, g50State as any, {
  incremental: true,
});
const stutterFull = graph50Contract.checkInvariants(g50State as any, g50State as any, {
  incremental: false,
});
check(
  '50-entity stuttering checkInvariants incremental === full (ok & stuttering)',
  stutterInc.ok &&
    stutterInc.stuttering === true &&
    isDeepStrictEqual(stableNormalize(stutterInc), stableNormalize(stutterFull)),
);

const bumpInc = graph50Contract.apply(
  g50State as any,
  { type: 'bump_node', node_id: 'n07', delta: 1 },
  { incremental: true },
);
const bumpFull = graph50Contract.apply(
  g50State as any,
  { type: 'bump_node', node_id: 'n07', delta: 1 },
  { incremental: false },
);
check(
  '50-entity single-entity apply incremental === full',
  bumpInc.ok &&
    bumpInc.afterState?.nodes[7]?.seq === 8 &&
    isDeepStrictEqual(stableNormalize(bumpInc), stableNormalize(bumpFull)),
);

const checkInc = graph50Contract.check(
  g50State as any,
  { type: 'bump_node', node_id: 'n07', delta: 1 },
  bumpInc.afterState as any,
  { incremental: true },
);
const checkFull = graph50Contract.check(
  g50State as any,
  { type: 'bump_node', node_id: 'n07', delta: 1 },
  bumpInc.afterState as any,
  { incremental: false },
);
check(
  '50-entity single-entity check incremental === full',
  checkInc.ok && isDeepStrictEqual(stableNormalize(checkInc), stableNormalize(checkFull)),
);

const retargetInc = graph50Contract.apply(
  g50State as any,
  { type: 'retarget_edge', edge_id: 'e00', new_target: '$.nodes[20]' },
  { incremental: true },
);
const retargetFull = graph50Contract.apply(
  g50State as any,
  { type: 'retarget_edge', edge_id: 'e00', new_target: '$.nodes[20]' },
  { incremental: false },
);
check(
  '50-entity $referrers edge-retarget failure on untouched n01 incremental === full',
  !retargetInc.ok &&
    retargetInc.errors.some(
      (e) => e.phase === 'entity_invariant' && e.entity?.key === 'n01' && e.id?.endsWith('node_matched_rules'),
    ) &&
    isDeepStrictEqual(stableNormalize(retargetInc), stableNormalize(retargetFull)),
);

const StrictItem = Type.Object({ id: Type.String(), gen: Type.Integer({ minimum: 0 }) }, { name: 'StrictItem' });
const Strict50 = Type.Object({ items: Type.Array(StrictItem) }, { name: 'Strict50' });
const strict50Contract = Transition.define({
  name: 'Strict50Contract',
  state: Strict50,
  types: { StrictItem, Strict50 },
  identities: [Transition.identity(StrictItem, ['id'])],
  entityInvariants: [
    Transition.monotonic(StrictItem, 'gen', 'strictly_increasing', { name: 'strict_gen' }),
  ],
});
const s50Base = {
  items: Array.from({ length: 50 }, (_, i) => ({ id: `k${String(i).padStart(2, '0')}`, gen: 1 })),
};
const s50OneSkipped = {
  items: s50Base.items.map((it, i) => ({ id: it.id, gen: i === 49 ? 1 : 2 })),
};
const s50AllInc = {
  items: s50Base.items.map((it) => ({ id: it.id, gen: 2 })),
};

const strictStutterInc = strict50Contract.checkInvariants(s50Base, s50Base, { incremental: true });
const strictStutterFull = strict50Contract.checkInvariants(s50Base, s50Base, { incremental: false });
check(
  '50-entity strictly_increasing rejects stuttering on all 50 items identically (incremental === full)',
  !strictStutterInc.ok &&
    strictStutterInc.stuttering === true &&
    strictStutterInc.errors.length === 50 &&
    isDeepStrictEqual(stableNormalize(strictStutterInc), stableNormalize(strictStutterFull)),
);

const strictSkipInc = strict50Contract.checkInvariants(s50Base, s50OneSkipped, { incremental: true });
const strictSkipFull = strict50Contract.checkInvariants(s50Base, s50OneSkipped, { incremental: false });
check(
  '50-entity strictly_increasing rejects single non-incremented item identically (incremental === full)',
  !strictSkipInc.ok &&
    strictSkipInc.errors.length === 1 &&
    strictSkipInc.errors[0]?.entity?.key === 'k49' &&
    isDeepStrictEqual(stableNormalize(strictSkipInc), stableNormalize(strictSkipFull)),
);

const strictOkInc = strict50Contract.checkInvariants(s50Base, s50AllInc, { incremental: true });
const strictOkFull = strict50Contract.checkInvariants(s50Base, s50AllInc, { incremental: false });
check(
  '50-entity strictly_increasing passes when all 50 items increment identically (incremental === full)',
  strictOkInc.ok && isDeepStrictEqual(stableNormalize(strictOkInc), stableNormalize(strictOkFull)),
);

console.log('== transition: pure host adapters (toReducer, toSafeReducer, toGuard, wrapUpdater) ==');
const topoContract = buildTopologyTransitionContract();
const reducer = toReducer(topoContract);
const safeReducer = toSafeReducer(topoContract);
const guard = toGuard(topoContract);

const baseTopoState = {
  services: [
    {
      id: 'gw',
      host: 'gw.internal',
      port: 8080,
      replicas: 2,
      revision: 1,
      quota_bytes: 1024n,
      load_factor: 1.0,
    },
    {
      id: 'auth',
      host: 'auth.internal',
      port: 9000,
      replicas: 2,
      revision: 1,
      quota_bytes: 9007199254740993n,
      load_factor: 6.0,
    },
  ],
  links: [{ id: 'lnk-1', source: '$.services[0]', target: '$.services[1]' }],
};

const validScaleEv = { type: 'scale_service', service_id: 'gw', replicas: 5 };
const invalidScaleEv = { type: 'scale_service', service_id: 'gw', replicas: 0 };

const reducedNext = reducer(baseTopoState, validScaleEv) as TypedStateOut;
let reducerThrew = false;
let reducerPhase = '';
try {
  reducer(baseTopoState, invalidScaleEv);
} catch (err) {
  if (err instanceof TransitionError) {
    reducerThrew = true;
    reducerPhase = err.issues[0]?.phase ?? '';
  }
}
check(
  'toReducer returns next state on valid event and throws TransitionError on precondition error',
  reducedNext.services[0]?.replicas === 5 &&
    reducedNext.services[0]?.revision === 2 &&
    reducedNext.services[0]?.endpoint === 'gw.internal:8080' &&
    reducerThrew &&
    reducerPhase === 'precondition',
);

const safeOk = safeReducer(baseTopoState, validScaleEv);
const safeFail = safeReducer(baseTopoState, invalidScaleEv);
check(
  'toSafeReducer returns TransitionResult without throwing on valid/invalid events',
  safeOk.ok &&
    (safeOk.afterState as TypedStateOut | undefined)?.services[0]?.replicas === 5 &&
    !safeFail.ok &&
    safeFail.afterState === undefined &&
    safeFail.issues.some((i) => i.phase === 'precondition'),
);

check(
  'toGuard supports XState v5 { context, event }, { state } + event, and (state, event)',
  guard({ context: baseTopoState, event: validScaleEv }) === true &&
    guard({ context: baseTopoState, event: invalidScaleEv }) === false &&
    guard({ state: baseTopoState }, validScaleEv) === true &&
    guard({ state: baseTopoState }, invalidScaleEv) === false &&
    guard(baseTopoState, validScaleEv) === true &&
    guard(baseTopoState, invalidScaleEv) === false &&
    guard({ context: { services: 'bad', links: [] }, event: validScaleEv }) === false,
);

const updateStateValid = wrapUpdater(topoContract, (before: typeof baseTopoState) => ({
  ...before,
  services: [
    { ...before.services[0], replicas: 4, revision: 2 },
    before.services[1],
  ],
}));
const updatedStateOut = updateStateValid(baseTopoState) as TypedStateOut;

const updateInvariantBad = wrapUpdater(topoContract, (before: typeof baseTopoState) => ({
  ...before,
  services: [
    { ...before.services[0], revision: 0 },
    before.services[1],
  ],
}));
let invUpdaterThrew = false;
try {
  updateInvariantBad(baseTopoState);
} catch (err) {
  invUpdaterThrew = err instanceof TransitionError;
}

const updateWithEvent = wrapUpdater(
  topoContract,
  (before: typeof baseTopoState, ev: { type: string; targets: string[] }) => ({
    ...before,
    services: before.services.map((s) =>
      ev.targets.includes(s.id)
        ? { ...s, replicas: s.id === 'gw' ? 3 : 1, revision: s.revision + 1 }
        : s,
    ),
  }),
  { transition: 'rebalance_replicas' },
);
const rebalancedOut = updateWithEvent(baseTopoState, {
  type: 'rebalance_replicas',
  targets: ['gw', 'auth'],
}) as TypedStateOut;

let frameUpdaterThrew = false;
let frameUpdaterPhase = '';
try {
  const badFrameUpdater = wrapUpdater(
    topoContract,
    (before: typeof baseTopoState) => ({
      ...before,
      services: [
        { ...before.services[0], host: 'mutated.internal' },
        before.services[1],
      ],
    }),
    { transition: 'rebalance_replicas' },
  );
  badFrameUpdater(baseTopoState, {
    type: 'rebalance_replicas',
    targets: ['gw', 'auth'],
  });
} catch (err) {
  if (err instanceof TransitionError) {
    frameUpdaterThrew = true;
    frameUpdaterPhase = err.issues[0]?.phase ?? '';
  }
}

check(
  'wrapUpdater validates both invariant-only and transition-aware updaters',
  updatedStateOut.services[0]?.replicas === 4 &&
    invUpdaterThrew &&
    rebalancedOut.services[0]?.replicas === 3 &&
    rebalancedOut.services[1]?.replicas === 1 &&
    frameUpdaterThrew &&
    frameUpdaterPhase === 'frame',
);

total();
