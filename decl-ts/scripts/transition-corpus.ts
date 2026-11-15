/**
 * Reference driver for `tests/transition/cases.json` covering all six Stage 3
 * parity scenarios (`docs/design/08_stage3_state_transitions.md` §6.1).
 *
 * Notice `runAll()` executes strictly from the checked-in JSON fixtures
 * (`tests/transition/*.transition.json` + `tests/transition/cases.json`) using
 * `parseTransitionIr` + `compileTransition` with zero parser/WASM or builder
 * runtime dependencies, matching the Rust and Python corpus drivers.
 */
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  Assert,
  Diagnostic,
  Expr,
  Transition,
  TransitionError,
  Type,
  When,
  compileTransition,
  coreValueToJson,
  ctx,
  jsonToCoreValue,
  parseTransitionIr,
  serializeTransitionIr,
  stateHash,
  std,
  tpl,
  validateTransitionIr,
  type CompiledTransition,
  type MergePolicy,
  type TraceStepInput,
  type TransitionIrEnvelope,
  type TransitionIssue,
} from '../src/core.ts';

export type TransitionCase = {
  name: string;
  op: string;
  envelope_file?: string;
  raw?: string;
  variants?: { label: string; raw: string }[];
  samples?: { label: string; a_json: string; b_json: string; expect_equal: boolean }[];
  state?: unknown;
  state_json?: string;
  before?: unknown;
  before_json?: string;
  after?: unknown;
  after_json?: string;
  event?: unknown;
  base?: unknown;
  left?: unknown;
  right?: unknown;
  initial?: unknown;
  states?: unknown[];
  steps?: TraceStepInput<unknown>[];
  options?: Record<string, unknown>;
};

export type Answer = Record<string, unknown>;

const here = dirname(fileURLToPath(import.meta.url));
export const root = resolve(here, '..', '..');

function normalizeValue(v: unknown): unknown {
  if (typeof v === 'bigint') return v.toString();
  if (Array.isArray(v)) return v.map(normalizeValue);
  if (v && typeof v === 'object') {
    const out: Record<string, unknown> = {};
    for (const [k, val] of Object.entries(v as Record<string, unknown>)) {
      if (val !== undefined) out[k] = normalizeValue(val);
    }
    return out;
  }
  return v;
}

function summarizeIssues(issues: TransitionIssue[]): Answer[] {
  return issues.map((i) => ({
    phase: i.phase,
    ...(i.code !== undefined ? { code: i.code } : {}),
    ...(i.id !== undefined ? { id: i.id } : {}),
    severity: i.severity,
    message: i.message,
    path: i.path,
    decl_path: i.decl_path,
    ...(i.before_path !== undefined ? { before_path: i.before_path } : {}),
    ...(i.after_path !== undefined ? { after_path: i.after_path } : {}),
    ...(i.event_path !== undefined ? { event_path: i.event_path } : {}),
    ...(i.entity !== undefined ? { entity: i.entity } : {}),
  }));
}

function decodeStateInput(rawObj: unknown, rawJson?: string): unknown {
  return rawJson !== undefined ? jsonToCoreValue(rawJson) : rawObj;
}

function loadCompiledFromFile(relPath: string): {
  envelope: TransitionIrEnvelope;
  compiled: CompiledTransition<any, any>;
} {
  const rawText = readFileSync(relPath, 'utf8');
  const parsed = parseTransitionIr(rawText);
  assert.equal(
    parsed.ok,
    true,
    `failed to parse ${relPath}: ${JSON.stringify(parsed.diagnostics)}`,
  );
  const compiled = compileTransition(parsed.envelope!);
  return { envelope: parsed.envelope!, compiled };
}

export function buildTopologyTransitionContract(): CompiledTransition<any, any> {
  const Port = Type.Integer({ minimum: 1, maximum: 65535, name: 'Port' });
  const LinkRef = Type.RefType('Link');
  const HighReplicas = Diagnostic('high_replicas', [{ name: 'replicas', type: Type.Integer() }], {
    severity: 'warn',
    message: ({ replicas }) => tpl`replica count ${replicas} exceeds 16`,
  });

  const Service = Type.Object(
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
        inbound_count: [Type.Integer(), std.array.count(ctx.referrers(LinkRef, 'target'))],
      },
      asserts: [Assert('scaled', $.replicas.le(16), { diag: HighReplicas($.replicas) })],
    }),
    { name: 'Service' },
  );

  const Link = Type.Object(
    {
      id: Type.String(),
      source: Type.Ref(Service),
      target: Type.Ref(Service),
    },
    { name: 'Link' },
  );

  const Topology = Type.Object(
    {
      services: Type.Array(Service),
      links: Type.Array(Link),
    },
    { name: 'Topology' },
  );

  const ServiceInput = Type.Object(
    {
      id: Type.String(),
      host: Type.String(),
      port: Port,
      replicas: Type.Default(Type.Integer({ minimum: 1 }), 1),
      revision: Type.Default(Type.Integer({ minimum: 1 }), 1),
      quota_bytes: Type.Default(Type.BigInt(), 0n),
      load_factor: Type.Default(Type.Number(), 1.0),
    },
    { name: 'ServiceInput' },
  );

  const LinkInput = Type.Object(
    {
      id: Type.String(),
      source: Type.String(),
      target: Type.String(),
    },
    { name: 'LinkInput' },
  );

  const AddServiceEvent = Type.Object(
    {
      type: Type.Literal('add_service'),
      service: ServiceInput,
    },
    { name: 'AddServiceEvent' },
  );

  const AddLinkEvent = Type.Object(
    {
      type: Type.Literal('add_link'),
      link: LinkInput,
    },
    { name: 'AddLinkEvent' },
  );

  const ScaleServiceEvent = Type.Object(
    {
      type: Type.Literal('scale_service'),
      service_id: Type.String(),
      replicas: Type.Integer(),
    },
    { name: 'ScaleServiceEvent' },
  );

  const RebalanceReplicasEvent = Type.Object(
    {
      type: Type.Literal('rebalance_replicas'),
      targets: Type.Array(Type.String()),
    },
    { name: 'RebalanceReplicasEvent' },
  );

  const TopologyEvent = Type.Union(
    [AddServiceEvent, AddLinkEvent, ScaleServiceEvent, RebalanceReplicasEvent],
    { name: 'TopologyEvent' },
  );

  return Transition.define({
    name: 'TopologyTransitions',
    state: Topology,
    event: TopologyEvent,
    types: { Port, Service, Link, Topology, ServiceInput, LinkInput, TopologyEvent },
    diagnostics: [HighReplicas],
    identities: [
      Transition.identity(Service, ['id'], { scope: 'universe' }),
      Transition.identity(Link, ['id'], { scope: 'universe' }),
    ],
    entityInvariants: [
      Transition.immutable(Service, ['id'], { name: 'stable_service_id' }),
      Transition.immutable(Link, ['source', 'target'], { name: 'stable_link_endpoints' }),
      Transition.monotonic(Service, 'revision', 'non_decreasing', {
        name: 'revision_non_decreasing',
      }),
    ],
    transitions: {
      add_service: Transition.fn({
        tagField: 'type',
        tagValue: 'add_service',
        event: AddServiceEvent,
        preconditions: ({ event, before_entities }) => [
          Assert('unique_service_id', Expr.not(Expr.in(event.service.id, before_entities.Service))),
        ],
        compute: ({ before, event }) =>
          Expr.with(before, {
            services: before.services.concat([event.service]),
          }),
      }),
      add_link: Transition.fn({
        tagField: 'type',
        tagValue: 'add_link',
        event: AddLinkEvent,
        preconditions: ({ event, before_entities }) => [
          Assert('unique_link_id', Expr.not(Expr.in(event.link.id, before_entities.Link))),
        ],
        compute: ({ before, event }) =>
          Expr.with(before, {
            links: before.links.concat([event.link]),
          }),
      }),
      scale_service: Transition.fn({
        tagField: 'type',
        tagValue: 'scale_service',
        event: ScaleServiceEvent,
        preconditions: ({ event, before_entities }) => [
          Assert('service_exists', Expr.in(event.service_id, before_entities.Service)),
          Assert('positive_replicas', event.replicas.ge(1)),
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
      rebalance_replicas: Transition.relation({
        tagField: 'type',
        tagValue: 'rebalance_replicas',
        event: RebalanceReplicasEvent,
        preconditions: ({ event }) => [
          Assert('at_least_two_targets', std.array.count(event.targets).ge(2)),
        ],
        frame: {
          default: 'preserve_unmentioned',
          mutableEntities: [
            {
              type: Service,
              keysExpr: ({ event }) => event.targets,
              fields: ['replicas', 'revision'],
            },
          ],
          forbidAdd: [Service, Link],
          forbidRemove: [Service, Link],
        },
        postconditions: ({ before, after }) => [
          Assert(
            'conserve_total_replicas',
            std.array
              .sum(Expr.comp([{ iter: after.services, as: 's' }], (s) => s.prop('replicas')))
              .eq(
                std.array.sum(
                  Expr.comp([{ iter: before.services, as: 's' }], (s) => s.prop('replicas')),
                ),
              ),
          ),
        ],
      }),
    },
  });
}

export function buildRouterPortsContract(): CompiledTransition<any, any> {
  const PortItem = Type.Object(
    {
      name: Type.String(),
      speed_gbps: Type.Integer({ minimum: 1 }),
    },
    { name: 'PortItem' },
  );
  const Router = Type.Object(
    {
      id: Type.String(),
      ports: Type.Array(PortItem),
    },
    { name: 'Router' },
  );
  const NetworkState = Type.Object(
    {
      routers: Type.Array(Router),
    },
    { name: 'NetworkState' },
  );
  return Transition.define({
    name: 'RouterPorts',
    state: NetworkState,
    types: { PortItem, Router, NetworkState },
    identities: [
      Transition.identity(Router, ['id'], { scope: 'universe' }),
      Transition.identity(PortItem, ['name'], { scope: 'parent' }),
    ],
  });
}

export function buildStrictInvariantsContract(): CompiledTransition<any, any> {
  const EdgeRef = Type.RefType('Edge');
  const Node = Type.Object(
    {
      id: Type.String(),
      seq: Type.Integer({ minimum: 0 }),
      gen: Type.Integer({ minimum: 0 }),
      active: Type.Boolean(),
    },
    () => ({
      derived: {
        inbound_count: [Type.Integer(), std.array.count(ctx.referrers(EdgeRef, 'target'))],
      },
    }),
    { name: 'Node' },
  );
  const Edge = Type.Object(
    {
      id: Type.String(),
      source: Type.Ref(Node),
      target: Type.Ref(Node),
    },
    { name: 'Edge' },
  );
  const GraphState = Type.Object(
    {
      nodes: Type.Array(Node),
      edges: Type.Array(Edge),
      max_nodes: Type.Default(Type.Integer({ minimum: 1 }), 10),
    },
    { name: 'GraphState' },
  );
  return Transition.define({
    name: 'StrictInvariants',
    state: GraphState,
    types: { Node, Edge, GraphState },
    identities: [
      Transition.identity(Node, ['id'], { scope: 'universe' }),
      Transition.identity(Edge, ['id'], { scope: 'universe' }),
    ],
    entityInvariants: [
      Transition.immutable(Node, ['id'], { name: 'stable_node_id' }),
      Transition.monotonic(Node, 'gen', 'strictly_increasing', { name: 'strict_gen' }),
      Transition.monotonic(Node, 'seq', 'non_decreasing', { name: 'nondec_seq' }),
      Transition.onAdded(
        Node,
        ({ after_entity }) => Assert('initial_gen_positive', after_entity.gen.ge(1)),
        {
          name: 'node_added_gen',
        },
      ),
      Transition.onRemoved(
        Node,
        ({ before_entity }) => Assert('cannot_remove_active', Expr.not(before_entity.active)),
        { name: 'node_remove_inactive' },
      ),
      Transition.onMatched(
        Node,
        ({ moved, before_entity, after_entity }) => [
          When(moved, [Assert('active_on_move', after_entity.active)]),
          Assert(
            'active_keeps_inbound',
            Expr.not(after_entity.active).or(
              after_entity.inbound_count.ge(before_entity.inbound_count),
            ),
          ),
        ],
        { name: 'node_matched_rules' },
      ),
    ],
    stateInvariants: [
      ({ after }) => [Assert('node_count_limit', std.array.count(after.nodes).le(after.max_nodes))],
    ],
  });
}

function writeCorpusFixtures(): void {
  process.chdir(root);
  const fixtures: [string, CompiledTransition<any, any>][] = [
    ['tests/transition/topology.transition.json', buildTopologyTransitionContract()],
    ['tests/transition/router_ports.transition.json', buildRouterPortsContract()],
    ['tests/transition/invariants_strict.transition.json', buildStrictInvariantsContract()],
  ];
  for (const [path, compiled] of fixtures) {
    const serialized = `${compiled.serializeIr()}\n`;
    const errs = validateTransitionIr(JSON.parse(serialized));
    assert.equal(errs.length, 0, `${path} failed validateTransitionIr: ${JSON.stringify(errs)}`);
    writeFileSync(path, serialized);
  }
}

function runIrRoundtrip(c: TransitionCase): Answer {
  const rel = c.envelope_file!;
  const raw = readFileSync(rel, 'utf8');
  const parsed1 = parseTransitionIr(raw);
  assert.equal(parsed1.ok, true);
  const ser1 = serializeTransitionIr(parsed1.envelope!);
  const parsed2 = parseTransitionIr(ser1);
  assert.equal(parsed2.ok, true);
  const ser2 = serializeTransitionIr(parsed2.envelope!);
  const compiled = compileTransition(parsed2.envelope!);
  const insp = compiled.inspect();

  const sampleResults = (c.samples ?? []).map((s) => {
    const ha = stateHash(jsonToCoreValue(s.a_json), compiled);
    const hb = stateHash(jsonToCoreValue(s.b_json), compiled);
    const equal = ha === hb;
    assert.equal(equal, s.expect_equal, `stateHash mismatch for sample ${s.label}`);
    return { label: s.label, equal, matches_expectation: equal === s.expect_equal };
  });

  return {
    name: c.name,
    parse_ok: parsed1.ok && parsed2.ok,
    roundtrip_identical: ser1 === ser2,
    validate_issues: validateTransitionIr(parsed2.envelope!).length,
    transition_names: insp.transition_names,
    identity_types: insp.identities.map((id) => id.type),
    entity_invariant_count: insp.entity_invariants.length,
    state_portable: insp.state_summary.portable,
    samples: sampleResults,
  };
}

function runIrFailClosedSuite(c: TransitionCase): Answer {
  const results = (c.variants ?? []).map((v) => {
    const parsed = parseTransitionIr(v.raw);
    if (!parsed.ok || !parsed.envelope) {
      return {
        label: v.label,
        ok: false,
        stage: 'parse',
        issues: summarizeIssues(parsed.diagnostics),
      };
    }
    try {
      compileTransition(parsed.envelope);
      return { label: v.label, ok: true, stage: 'compile', issues: [] };
    } catch (err) {
      if (err instanceof TransitionError) {
        return {
          label: v.label,
          ok: false,
          stage: 'compile',
          issues: summarizeIssues(err.issues),
        };
      }
      throw err;
    }
  });
  return { name: c.name, variants: results };
}

function runDiffCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const before = decodeStateInput(c.before, c.before_json);
  const after = decodeStateInput(c.after, c.after_json);
  const d = compiled.diff(before, after);
  const byTypeSummary: Record<string, Record<string, string[]>> = {};
  for (const [t, g] of Object.entries(d.by_type)) {
    byTypeSummary[t] = {
      added: g.added.map((x) => x.key),
      removed: g.removed.map((x) => x.key),
      moved: g.moved.map((x) => x.key),
      modified: g.modified.map((x) => x.key),
      unchanged: g.unchanged.map((x) => x.key),
    };
  }
  return {
    name: c.name,
    ok: d.ok,
    stuttering: d.stuttering,
    has_changes: d.has_changes,
    same_hash: d.before_hash === d.after_hash,
    by_type: byTypeSummary,
    changes: d.changes,
    issues: summarizeIssues(d.issues),
  };
}

function runValidateStateCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const state = decodeStateInput(c.state, c.state_json);
  const res = compiled.validateState(state);
  return {
    name: c.name,
    ok: res.ok,
    portable: res.portable,
    has_hash: typeof res.hash === 'string' && /^[0-9a-f]{64}$/.test(res.hash),
    value: res.value,
    issues: summarizeIssues(res.issues),
  };
}

function runCheckInvariantsCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const before = decodeStateInput(c.before, c.before_json);
  const after = decodeStateInput(c.after, c.after_json);
  const incRes = compiled.checkInvariants(before, after, { incremental: true });
  const fullRes = compiled.checkInvariants(before, after, { incremental: false });
  assert.deepEqual(normalizeValue(incRes), normalizeValue(fullRes));
  return {
    name: c.name,
    ok: incRes.ok,
    incremental_matches_full: true,
    stuttering: incRes.stuttering ?? false,
    before_hash_eq_after_hash: incRes.before_hash === incRes.after_hash,
    issues: summarizeIssues(incRes.issues),
  };
}

function runApplyCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const before = decodeStateInput(c.before, c.before_json);
  const opts = c.options as { transition?: string; incremental?: boolean } | undefined;
  const incRes = compiled.apply(before, c.event, { ...(opts ?? {}), incremental: true });
  const fullRes = compiled.apply(before, c.event, { ...(opts ?? {}), incremental: false });
  assert.deepEqual(normalizeValue(incRes), normalizeValue(fullRes));
  return {
    name: c.name,
    ok: incRes.ok,
    portable: incRes.portable,
    transition: incRes.transition,
    stuttering: incRes.stuttering ?? false,
    incremental_matches_full: true,
    after_state: incRes.afterState,
    ...(incRes.ok && incRes.afterState !== undefined
      ? { after_state_json: coreValueToJson(compiled.toCanonicalStateCoreValue(incRes.afterState)) }
      : {}),
    diff_has_changes: incRes.diff?.has_changes,
    warnings_count: incRes.warnings.length,
    errors_count: incRes.errors.length,
    issues: summarizeIssues(incRes.issues),
  };
}

function runCheckCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const before = decodeStateInput(c.before, c.before_json);
  const after = decodeStateInput(c.after, c.after_json);
  const opts = c.options as
    { transition?: string; incremental?: boolean; enforceDeterministicMatch?: boolean } | undefined;
  const incRes = compiled.check(before, c.event, after, { ...(opts ?? {}), incremental: true });
  const fullRes = compiled.check(before, c.event, after, { ...(opts ?? {}), incremental: false });
  assert.deepEqual(normalizeValue(incRes), normalizeValue(fullRes));
  return {
    name: c.name,
    ok: incRes.ok,
    transition: incRes.transition,
    stuttering: incRes.stuttering ?? false,
    incremental_matches_full: true,
    after_state: incRes.afterState,
    issues: summarizeIssues(incRes.issues),
  };
}

function runSimulateTraceCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const opts = c.options as
    { maxSteps?: number; stopOnError?: boolean; incremental?: boolean } | undefined;
  const incRes = compiled.simulateTrace(c.initial, c.steps ?? [], {
    ...(opts ?? {}),
    incremental: true,
  });
  const fullRes = compiled.simulateTrace(c.initial, c.steps ?? [], {
    ...(opts ?? {}),
    incremental: false,
  });
  assert.deepEqual(normalizeValue(incRes), normalizeValue(fullRes));
  return {
    name: c.name,
    ok: incRes.ok,
    states_count: incRes.states.length,
    hashes_count: incRes.hashes.length,
    steps_ok: incRes.steps.map((s) => ({
      index: s.index,
      ok: s.ok,
      transition: s.transition,
      stuttering: s.stuttering ?? false,
    })),
    final_state: incRes.final_state,
    issues: summarizeIssues(incRes.issues),
  };
}

function runCheckTraceCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const opts = c.options as
    { enforceDeterministicMatch?: boolean; incremental?: boolean } | undefined;
  const incRes = compiled.checkTrace(c.states ?? [], c.steps ?? [], {
    ...(opts ?? {}),
    incremental: true,
  });
  const fullRes = compiled.checkTrace(c.states ?? [], c.steps ?? [], {
    ...(opts ?? {}),
    incremental: false,
  });
  assert.deepEqual(normalizeValue(incRes), normalizeValue(fullRes));
  return {
    name: c.name,
    ok: incRes.ok,
    states_count: incRes.states.length,
    steps_ok: incRes.steps.map((s) => ({ index: s.index, ok: s.ok, transition: s.transition })),
    issues: summarizeIssues(incRes.issues),
  };
}

function runCheckConcurrentMergeCase(c: TransitionCase): Answer {
  const { compiled } = loadCompiledFromFile(c.envelope_file!);
  const opts = c.options as
    { policy?: MergePolicy; expectedStateHash?: string; candidateMerged?: unknown } | undefined;
  const incRes = compiled.checkConcurrentMerge(c.base, c.left, c.right, {
    ...(opts ?? {}),
    incremental: true,
  });
  const fullRes = compiled.checkConcurrentMerge(c.base, c.left, c.right, {
    ...(opts ?? {}),
    incremental: false,
  });
  assert.deepEqual(normalizeValue(incRes), normalizeValue(fullRes));
  return {
    name: c.name,
    ok: incRes.ok,
    policy: incRes.policy,
    incremental_matches_full: true,
    merged_state: incRes.merged_state,
    conflicts: incRes.conflicts,
    issues: summarizeIssues(incRes.issues),
  };
}

function runCaseRaw(c: TransitionCase): Answer {
  switch (c.op) {
    case 'ir_roundtrip':
      return runIrRoundtrip(c);
    case 'ir_fail_closed':
      return runIrFailClosedSuite(c);
    case 'diff':
      return runDiffCase(c);
    case 'validate_state':
      return runValidateStateCase(c);
    case 'check_invariants':
      return runCheckInvariantsCase(c);
    case 'apply':
      return runApplyCase(c);
    case 'check':
      return runCheckCase(c);
    case 'simulate_trace':
      return runSimulateTraceCase(c);
    case 'check_trace':
      return runCheckTraceCase(c);
    case 'check_concurrent_merge':
      return runCheckConcurrentMergeCase(c);
    default:
      throw new Error(`unknown transition corpus op: ${c.op} (${c.name})`);
  }
}

export function runCase(c: TransitionCase): Answer {
  return normalizeValue(runCaseRaw(c)) as Answer;
}

/** Run every case in tests/transition/cases.json from the repository root (zero parser/WASM). */
export function runAll(): { cases: TransitionCase[]; answers: Answer[] } {
  process.chdir(root);
  const cases: TransitionCase[] = JSON.parse(readFileSync('tests/transition/cases.json', 'utf8'));
  const answers = cases.map((c) => runCase(c));
  return { cases, answers };
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  if (process.argv.includes('--write-fixtures')) {
    writeCorpusFixtures();
    console.log('wrote tests/transition/*.transition.json fixtures');
  } else {
    const out = `${JSON.stringify(runAll().answers, null, 2)}\n`;
    if (process.argv.includes('--write')) {
      writeFileSync(resolve(root, 'tests/transition/expected.json'), out);
      console.log('wrote tests/transition/expected.json');
    } else {
      process.stdout.write(out);
    }
  }
}
