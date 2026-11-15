/**
 * Stage 3 state transition benchmark driver (same workloads as Rust/Python drivers).
 *
 * Uses `decl-lang/core` with zero parser/WASM initialization.
 */
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import type * as CoreNs from '../src/core.ts';

const repo = resolve(process.env.DECL_BENCH_REPO ?? '.');
const distCore = join(repo, 'decl-ts/dist/core.js');
const entryUrl = pathToFileURL(
  existsSync(distCore) ? distCore : join(repo, 'decl-ts/src/core.ts'),
).href;
const core = (await import(entryUrl)) as typeof CoreNs;
const { Assert, Expr, Transition, Type, ctx, std, tpl } = core;

type BenchConfig = {
  sizes: number[];
  steps: number;
  warmups: number;
  samples: number;
};

type BenchRow = {
  suite: string;
  mode: string;
  size: number;
  ops: number;
  samples_ms: number[];
  median_ms: number;
  per_op_us: number;
  ops_per_sec: number;
};

type ServiceJson = {
  id: string;
  host: string;
  port: number;
  replicas: number;
  revision: number;
};

type LinkJson = {
  id: string;
  source: string;
  target: string;
};

type TopologyJson = {
  services: ServiceJson[];
  links: LinkJson[];
};

type ScaleEventJson = {
  type: 'scale_service';
  service_id: string;
  replicas: number;
};

type RebalanceEventJson = {
  type: 'rebalance';
  targets: string[];
};

type BenchEventJson = ScaleEventJson | RebalanceEventJson;

function buildBenchTransitionContract(): CoreNs.CompiledTransition<any, BenchEventJson> {
  const Port = Type.Integer({ minimum: 1, maximum: 65535, name: 'Port' });
  const LinkRef = Type.RefType('Link');
  const Service = Type.Object(
    {
      id: Type.String(),
      host: Type.String(),
      port: Port,
      replicas: Type.Default(Type.Integer({ minimum: 1 }), 1),
      revision: Type.Default(Type.Integer({ minimum: 1 }), 1),
    },
    ($) => ({
      derived: {
        endpoint: [Type.String(), tpl`${$.host}:${$.port}`],
        inbound_count: [Type.Integer(), std.array.count(ctx.referrers(LinkRef, 'target'))],
      },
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
  const ScaleServiceEvent = Type.Object(
    {
      type: Type.Literal('scale_service'),
      service_id: Type.String(),
      replicas: Type.Integer(),
    },
    { name: 'ScaleServiceEvent' },
  );
  const RebalanceEvent = Type.Object(
    {
      type: Type.Literal('rebalance'),
      targets: Type.Array(Type.String()),
    },
    { name: 'RebalanceEvent' },
  );
  const TopologyEvent = Type.Union([ScaleServiceEvent, RebalanceEvent], {
    name: 'TopologyEvent',
  });

  return Transition.define({
    name: 'BenchTopologyTransitions',
    state: Topology,
    event: TopologyEvent,
    types: {
      Port,
      Service,
      Link,
      Topology,
      ScaleServiceEvent,
      RebalanceEvent,
      TopologyEvent,
    },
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
      Transition.onMatched(
        Service,
        ({ before_entity, after_entity }) => [
          Assert('replica_jump_limit', after_entity.replicas.le(before_entity.replicas.add(8))),
        ],
        { name: 'bounded_replica_delta' },
      ),
    ],
    stateInvariants: [
      ({ after }) => Assert('non_empty_services', std.array.count(after.services).ge(1)),
    ],
    transitions: {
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
      rebalance: Transition.relation({
        tagField: 'type',
        tagValue: 'rebalance',
        event: RebalanceEvent,
        preconditions: ({ event }) => [Assert('two_targets', std.array.count(event.targets).eq(2))],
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

function makeBaseState(size: number): TopologyJson {
  const services: ServiceJson[] = [];
  const links: LinkJson[] = [];
  for (let i = 0; i < size; i++) {
    services.push({
      id: `svc-${i}`,
      host: `10.0.${Math.floor(i / 250)}.${(i % 250) + 1}`,
      port: 8000 + (i % 1000),
      replicas: 500 + (i % 3),
      revision: 1,
    });
    links.push({
      id: `lnk-${i}`,
      source: `$.services[${i}]`,
      target: `$.services[${(i + 1) % size}]`,
    });
  }
  return { services, links };
}

function cloneState(s: TopologyJson): TopologyJson {
  return {
    services: s.services.map((x) => ({ ...x })),
    links: s.links.map((l) => ({ ...l })),
  };
}

function makeReorderedState(base: TopologyJson, idxA: number, idxB: number): TopologyJson {
  const next = cloneState(base);
  const tmp = next.services[idxA];
  next.services[idxA] = next.services[idxB];
  next.services[idxB] = tmp;
  const pathA = `$.services[${idxA}]`;
  const pathB = `$.services[${idxB}]`;
  const swapRef = (p: string): string => (p === pathA ? pathB : p === pathB ? pathA : p);
  next.links = next.links.map((l) => ({
    id: l.id,
    source: swapRef(l.source),
    target: swapRef(l.target),
  }));
  return next;
}

function measure(
  suite: string,
  mode: string,
  size: number,
  ops: number,
  warmups: number,
  samples: number,
  fn: (iter: number) => void,
): BenchRow {
  const times: number[] = [];
  for (let i = 0; i < warmups + samples; i++) {
    const start = performance.now();
    fn(i);
    const elapsed = performance.now() - start;
    if (i >= warmups) times.push(elapsed);
  }
  const sorted = [...times].sort((a, b) => a - b);
  const medianMs = sorted[Math.floor(sorted.length / 2)];
  return {
    suite,
    mode,
    size,
    ops,
    samples_ms: times,
    median_ms: medianMs,
    per_op_us: (medianMs * 1000) / ops,
    ops_per_sec: (ops * 1000) / medianMs,
  };
}

const configPath = process.argv[2] ?? join(repo, 'tests/benchmarks/transition.json');
const config = JSON.parse(readFileSync(configPath, 'utf8')) as BenchConfig;
const totalIters = config.warmups + config.samples;
const rows: BenchRow[] = [];

for (const size of config.sizes) {
  const steps = config.steps;
  const base = makeBaseState(size);
  const baseCopy = cloneState(base);

  const reorderedByIter: TopologyJson[][] = [];
  const scaleByIter: ScaleEventJson[][] = [];
  const rebalanceByIter: { event: RebalanceEventJson; candidate: TopologyJson }[][] = [];
  const mergeByIter: { left: TopologyJson; right: TopologyJson }[] = [];

  for (let iter = 0; iter < totalIters; iter++) {
    const reorderedRow: TopologyJson[] = [];
    const scaleRow: ScaleEventJson[] = [];
    const rebalanceRow: { event: RebalanceEventJson; candidate: TopologyJson }[] = [];
    const offset = Math.floor(iter / 2) + 1;
    for (let k = 0; k < steps; k++) {
      const aReord = (iter * steps + k) % size;
      const bReord = (aReord + offset + k) % size;
      const bSafe = bReord === aReord ? (aReord + 1) % size : bReord;
      reorderedRow.push(makeReorderedState(base, aReord, bSafe));

      const svcIdx = (k * 7) % size;
      scaleRow.push({
        type: 'scale_service',
        service_id: `svc-${svcIdx}`,
        replicas: 100 + iter * steps + k,
      });

      const a = (Math.floor(iter / 8) * 11 + k * 5) % size;
      const b = (a + 1) % size;
      const delta = 1 + (iter % 8);
      const cand = cloneState(base);
      cand.services[a].replicas += delta;
      cand.services[a].revision += 1;
      cand.services[b].replicas -= delta;
      cand.services[b].revision += 1;
      rebalanceRow.push({
        event: { type: 'rebalance', targets: [`svc-${a}`, `svc-${b}`] },
        candidate: cand,
      });
    }
    reorderedByIter.push(reorderedRow);
    scaleByIter.push(scaleRow);
    rebalanceByIter.push(rebalanceRow);

    const mDelta = 1 + (iter % 8);
    const leftIdx = iter % 10;
    const rightIdx = size - 1 - (iter % 10);
    const left = cloneState(base);
    left.services[leftIdx].replicas += mDelta;
    left.services[leftIdx].revision += 1;
    const right = cloneState(base);
    right.services[rightIdx].replicas += mDelta;
    right.services[rightIdx].revision += 1;
    mergeByIter.push({ left, right });
  }

  // Verify incremental === full equivalence once before timing.
  const eqContract = buildBenchTransitionContract();
  const eqStutterInc = eqContract.checkInvariants(base, baseCopy, { incremental: true });
  const eqStutterFull = eqContract.checkInvariants(base, baseCopy, { incremental: false });
  assert.equal(eqStutterInc.ok, true);
  assert.equal(eqStutterInc.stuttering, true);
  assert.equal(eqStutterInc.after_hash, eqStutterFull.after_hash);

  const eqReordInc = eqContract.checkInvariants(base, reorderedByIter[0][0], { incremental: true });
  const eqReordFull = eqContract.checkInvariants(base, reorderedByIter[0][0], {
    incremental: false,
  });
  assert.equal(eqReordInc.ok, true);
  assert.equal(eqReordInc.stuttering, false);
  assert.equal(eqReordInc.diff?.by_type.Service?.moved.length, 2);
  assert.equal(eqReordInc.diff?.by_type.Service?.modified.length, 0);
  assert.equal(eqReordInc.diff?.by_type.Link?.modified.length, 0);
  assert.equal(eqReordInc.after_hash, eqReordFull.after_hash);

  for (let k = 0; k < steps; k++) {
    const apInc = eqContract.apply(base, scaleByIter[0][k], { incremental: true });
    const apFull = eqContract.apply(base, scaleByIter[0][k], { incremental: false });
    assert.equal(apInc.ok, true);
    assert.equal(apInc.issues.length, 0);
    assert.equal(apInc.after_hash, apFull.after_hash);
  }
  const trInc = eqContract.simulateTrace(base, scaleByIter[0], { incremental: true });
  const trFull = eqContract.simulateTrace(base, scaleByIter[0], { incremental: false });
  assert.equal(trInc.ok, true);
  assert.equal(trInc.steps.length, steps);
  assert.equal(trInc.hashes[trInc.hashes.length - 1], trFull.hashes[trFull.hashes.length - 1]);

  const cStutterInc = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'stutter_check_inc',
      size,
      steps,
      config.warmups,
      config.samples,
      () => {
        for (let k = 0; k < steps; k++) {
          const res = cStutterInc.checkInvariants(base, baseCopy, { incremental: true });
          assert.equal(res.ok, true);
          assert.equal(res.stuttering, true);
        }
      },
    ),
  );

  const cStutterFull = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'stutter_check_full',
      size,
      steps,
      config.warmups,
      config.samples,
      () => {
        for (let k = 0; k < steps; k++) {
          const res = cStutterFull.checkInvariants(base, baseCopy, { incremental: false });
          assert.equal(res.ok, true);
          assert.equal(res.stuttering, true);
        }
      },
    ),
  );

  const cReordInc = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'reorder_invariant_inc',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        for (let k = 0; k < steps; k++) {
          const res = cReordInc.checkInvariants(base, reorderedByIter[iter][k], {
            incremental: true,
          });
          assert.equal(res.ok, true);
          assert.equal(res.diff?.by_type.Service?.modified.length, 0);
        }
      },
    ),
  );

  const cReordFull = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'reorder_invariant_full',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        for (let k = 0; k < steps; k++) {
          const res = cReordFull.checkInvariants(base, reorderedByIter[iter][k], {
            incremental: false,
          });
          assert.equal(res.ok, true);
          assert.equal(res.diff?.by_type.Service?.modified.length, 0);
        }
      },
    ),
  );

  const cApplyInc = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'single_apply_inc',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        for (let k = 0; k < steps; k++) {
          const res = cApplyInc.apply(base, scaleByIter[iter][k], { incremental: true });
          assert.equal(res.ok, true);
          assert.equal(res.issues.length, 0);
        }
      },
    ),
  );

  const cApplyFull = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'single_apply_full',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        for (let k = 0; k < steps; k++) {
          const res = cApplyFull.apply(base, scaleByIter[iter][k], { incremental: false });
          assert.equal(res.ok, true);
          assert.equal(res.issues.length, 0);
        }
      },
    ),
  );

  const cTraceInc = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'trace_simulate_inc',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        const res = cTraceInc.simulateTrace(base, scaleByIter[iter], { incremental: true });
        assert.equal(res.ok, true);
        assert.equal(res.steps.length, steps);
      },
    ),
  );

  const cTraceFull = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'trace_simulate_full',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        const res = cTraceFull.simulateTrace(base, scaleByIter[iter], { incremental: false });
        assert.equal(res.ok, true);
        assert.equal(res.steps.length, steps);
      },
    ),
  );

  const cRelCheck = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'relation_frame_check',
      size,
      steps,
      config.warmups,
      config.samples,
      (iter) => {
        for (let k = 0; k < steps; k++) {
          const item = rebalanceByIter[iter][k];
          const res = cRelCheck.check(base, item.event, item.candidate, { incremental: true });
          assert.equal(res.ok, true);
          assert.equal(res.issues.length, 0);
        }
      },
    ),
  );

  const cMerge = buildBenchTransitionContract();
  rows.push(
    measure(
      'topology_incremental',
      'concurrent_merge_disjoint',
      size,
      1,
      config.warmups,
      config.samples,
      (iter) => {
        const pair = mergeByIter[iter];
        const res = cMerge.checkConcurrentMerge(base, pair.left, pair.right, {
          policy: 'disjoint_entity_merge',
          incremental: true,
        });
        assert.equal(res.ok, true);
        assert.equal(res.conflicts.length, 0);
      },
    ),
  );

  if (size === config.sizes[0]) {
    const cCached = buildBenchTransitionContract();
    rows.push(
      measure(
        'compile_reuse',
        'cached_transition',
        size,
        steps,
        config.warmups,
        config.samples,
        (iter) => {
          for (let k = 0; k < steps; k++) {
            const res = cCached.apply(base, scaleByIter[iter][k], { incremental: true });
            assert.equal(res.ok, true);
            assert.equal(res.issues.length, 0);
          }
        },
      ),
    );
    rows.push(
      measure(
        'compile_reuse',
        'uncached_transition',
        size,
        steps,
        config.warmups,
        config.samples,
        (iter) => {
          for (let k = 0; k < steps; k++) {
            const fresh = buildBenchTransitionContract();
            const res = fresh.apply(base, scaleByIter[iter][k], { incremental: true });
            assert.equal(res.ok, true);
            assert.equal(res.issues.length, 0);
          }
        },
      ),
    );
  }
}

console.log(JSON.stringify(rows));
