// The IR corpus (tests/ir/cases.json) through the Stage 1 semantic core API
// (decl-ir/v1 builders, sourceToIr, universeToIr, compileModel, CompiledModel):
// every case run from the repository root, the answers printed as one JSON
// array in exact key order — what tests/parity/differential.py diffs across
// the three drivers and what decl-ts/tests/ir_test.ts compares with
// tests/ir/expected.json.
//
//     node decl-ts/scripts/ir-corpus.ts
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  compileModel,
  coreValueToJson,
  cv,
  defineModel,
  e,
  initParser,
  m,
  parseIr,
  serializeIr,
  sourceToIr,
  stripIrOrigins,
  t,
  universeToIr,
  type CoreDiagnostic,
  type CoreInput,
  type IrEnvelope,
} from '../src/index.ts';

export const root = join(dirname(fileURLToPath(import.meta.url)), '..', '..');

export type Case = {
  name: string;
  op: string;
  source?: string;
  entry?: string;
  outputs?: string[];
  input_json?: string;
  file?: string;
  raw?: string;
};

export type Answer = Record<string, unknown>;

const normalize = (v: unknown): unknown =>
  JSON.parse(JSON.stringify(v).split(JSON.stringify(root).slice(1, -1)).join('<root>'));

function semTuple(d: CoreDiagnostic): string {
  return JSON.stringify([d.code ?? null, d.id ?? null, d.severity, d.message, d.path]);
}

function diagsMatch(a: CoreDiagnostic[], b: CoreDiagnostic[]): boolean {
  if (a.length !== b.length) return false;
  return a.every((x, i) => semTuple(x) === semTuple(b[i]));
}

export function buildServiceGraphIr(): IrEnvelope {
  return defineModel('tests/ir/service_graph.decl', (mb) => {
    mb.type('Port', t.range(1n, 65535n), { exported: true });
    mb.diagnostic(
      'self_link',
      [{ name: 'host', type: t.string() }],
      'error',
      ['self link on ', e.name('host')],
      { exported: true },
    );
    mb.type(
      'Service',
      t.record([
        m.required('host', t.string()),
        m.defaulted('port', t.named('Port'), e.int(8080n)),
        m.defaulted('replicas', t.range(1n, 64n), e.int(2n)),
        m.defaulted('weight', t.float(), e.float(1.0)),
        m.derived('endpoint', e.template([e.name('host'), ':', e.name('port')])),
        m.derived(
          'inbound_count',
          e.call(e.member(e.member(e.name('std'), 'array'), 'count'), [
            e.referrers('Link', 'target'),
          ]),
        ),
        m.assert('scaled', e.bin('<=', e.name('replicas'), e.int(16n)), {
          tail: m.inline('warn', ['replica count ', e.name('replicas'), ' exceeds 16']),
        }),
      ]),
      { exported: true },
    );
    mb.type(
      'Link',
      t.record([
        m.required('source', t.ref(t.named('Service'))),
        m.required('target', t.ref(t.named('Service'))),
        m.assert('different_services', e.bin('!=', e.name('source'), e.name('target')), {
          tail: m.refTail('self_link', [e.member(e.name('source'), 'host')]),
        }),
      ]),
      { exported: true },
    );
    mb.type(
      'Topology',
      t.record([
        m.required('services', t.array(t.named('Service'))),
        m.required('links', t.array(t.named('Link'))),
        m.defaulted('big_id', t.int(), e.int(9007199254740993n)),
        m.defaulted('ratio', t.float(), e.float(6.0)),
      ]),
      { exported: true },
    );
    mb.input('topology', t.named('Topology'), {
      exported: true,
      fallback: e.obj([
        e.kv(
          'services',
          e.arr([
            e.obj([
              e.kv('host', e.str('api.internal')),
              e.kv('port', e.int(8080n)),
              e.kv('replicas', e.int(2n)),
            ]),
            e.obj([
              e.kv('host', e.str('db.internal')),
              e.kv('port', e.int(5432n)),
              e.kv('replicas', e.int(1n)),
            ]),
          ]),
        ),
        e.kv(
          'links',
          e.arr([
            e.obj([
              e.kv('source', e.index(e.name('services'), e.int(0n))),
              e.kv('target', e.index(e.name('services'), e.int(1n))),
            ]),
          ]),
        ),
      ]),
    });
    mb.type(
      'Summary',
      t.record([
        m.required('endpoints', t.array(t.string())),
        m.required('inbound', t.array(t.int())),
        m.required('weights', t.array(t.float())),
        m.required('big_id', t.int()),
        m.required('ratio', t.float()),
      ]),
      { exported: true },
    );
    mb.output(
      'demo',
      t.named('Summary'),
      e.obj([
        e.kv(
          'endpoints',
          e.comp(e.member(e.name('s'), 'endpoint'), [
            e.clause('s', e.member(e.name('topology'), 'services')),
          ]),
        ),
        e.kv(
          'inbound',
          e.comp(e.member(e.name('s'), 'inbound_count'), [
            e.clause('s', e.member(e.name('topology'), 'services')),
          ]),
        ),
        e.kv(
          'weights',
          e.comp(e.member(e.name('s'), 'weight'), [
            e.clause('s', e.member(e.name('topology'), 'services')),
          ]),
        ),
        e.kv('big_id', e.member(e.name('topology'), 'big_id')),
        e.kv('ratio', e.member(e.name('topology'), 'ratio')),
      ]),
      { exported: true },
    );
  });
}

function runCaseRaw(c: Case): Answer {
  switch (c.op) {
    case 'ir_roundtrip': {
      const srcPath = c.source!;
      const srcRes = sourceToIr(readFileSync(srcPath, 'utf8'), srcPath);
      if (!srcRes.ok || !srcRes.envelope) {
        return {
          name: c.name,
          ok: false,
          portable: false,
          roundtrip_idempotent: false,
          builder_ir_matches: false,
        };
      }
      const wire = serializeIr(srcRes.envelope);
      const reparsed = parseIr(wire, srcPath);
      const roundtripIdempotent =
        reparsed.ok && reparsed.envelope !== undefined && serializeIr(reparsed.envelope) === wire;
      const strippedWire = serializeIr(stripIrOrigins(srcRes.envelope));
      const builderWire = serializeIr(buildServiceGraphIr());
      const builderIrMatches = strippedWire === builderWire;
      return {
        name: c.name,
        ok: srcRes.ok && roundtripIdempotent && builderIrMatches,
        portable: srcRes.envelope.extensions.length === 0,
        roundtrip_idempotent: roundtripIdempotent,
        builder_ir_matches: builderIrMatches,
      };
    }
    case 'eval_default': {
      const srcPath = c.source!;
      const srcRes = sourceToIr(readFileSync(srcPath, 'utf8'), srcPath);
      const srcComp = srcRes.envelope ? compileModel(srcRes.envelope) : undefined;
      const bldComp = compileModel(buildServiceGraphIr());
      if (!srcComp?.ok || !srcComp.model || !bldComp.ok || !bldComp.model) {
        return {
          name: c.name,
          ok: false,
          portable: false,
          builder_matches: false,
          demo_json: '',
        };
      }
      const srcEv = srcComp.model.evaluate();
      const bldEv = bldComp.model.evaluate();
      const builderMatches =
        srcEv.ok && bldEv.ok && srcEv.outputsJson.demo === bldEv.outputsJson.demo;
      return {
        name: c.name,
        ok: srcEv.ok && builderMatches,
        portable: srcEv.portable,
        builder_matches: builderMatches,
        demo_json: srcEv.outputsJson.demo ?? '',
      };
    }
    case 'validate_bound': {
      const srcPath = c.source!;
      const srcRes = sourceToIr(readFileSync(srcPath, 'utf8'), srcPath);
      const srcComp = srcRes.envelope ? compileModel(srcRes.envelope) : undefined;
      const bldComp = compileModel(buildServiceGraphIr());
      if (!srcComp?.model || !bldComp.model) {
        return {
          name: c.name,
          ok: false,
          portable: false,
          builder_diags_match: false,
          diagnostics: srcComp?.diagnostics ?? srcRes.diagnostics,
        };
      }
      const inp: Record<string, CoreInput> = {
        topology: { kind: 'json', text: c.input_json! },
      };
      const srcVal = srcComp.model.validate(inp);
      const bldVal = bldComp.model.validate(inp);
      const builderDiagsMatch =
        srcVal.ok === bldVal.ok && diagsMatch(srcVal.diagnostics, bldVal.diagnostics);
      return {
        name: c.name,
        ok: srcVal.ok,
        portable: srcVal.portable,
        builder_diags_match: builderDiagsMatch,
        diagnostics: srcVal.diagnostics,
      };
    }
    case 'lossless_value_input': {
      const srcPath = c.source!;
      const srcRes = sourceToIr(readFileSync(srcPath, 'utf8'), srcPath);
      const comp = srcRes.envelope ? compileModel(srcRes.envelope) : undefined;
      if (!comp?.ok || !comp.model) {
        return {
          name: c.name,
          ok: false,
          portable: false,
          matches_outputs_json: false,
          demo_json: '',
        };
      }
      const valInput: CoreInput = {
        kind: 'value',
        value: cv.obj([
          [
            'services',
            cv.arr([
              cv.obj([
                ['host', cv.str('api.internal')],
                ['port', cv.int(8080n)],
                ['replicas', cv.int(2n)],
                ['weight', cv.float(6.0)],
              ]),
            ]),
          ],
          ['links', cv.arr([])],
          ['big_id', cv.int(9007199254740993n)],
          ['ratio', cv.float(6.0)],
        ]),
      };
      const ev = comp.model.evaluate({ inputs: { topology: valInput } });
      const valJson = ev.outputsValue.demo ? coreValueToJson(ev.outputsValue.demo) : '';
      const demoJson = ev.outputsJson.demo ?? '';
      const matchesOutputsJson = ev.ok && valJson === demoJson;
      return {
        name: c.name,
        ok: ev.ok && matchesOutputsJson,
        portable: ev.portable,
        matches_outputs_json: matchesOutputsJson,
        demo_json: demoJson,
      };
    }
    case 'programmatic_no_e4052': {
      const env = defineModel('<mem>', (mb) => {
        mb.input('flag', t.nullable(t.bool()), { exported: true, fallback: e.null() });
        mb.input('gate', t.bool(), { exported: true, fallback: e.bool(true) });
        mb.output(
          'allowed',
          t.bool(),
          e.bin('&&', e.bin('??', e.name('flag'), e.bool(true)), e.name('gate')),
          { exported: true },
        );
      });
      const comp = compileModel(env);
      if (!comp.ok || !comp.model) {
        return {
          name: c.name,
          ok: false,
          portable: comp.portable,
          compile_diagnostics: comp.diagnostics,
          default_allowed_json: '',
          override_allowed_json: '',
        };
      }
      const defEv = comp.model.evaluate();
      const ovrEv = comp.model.evaluate({ inputs: { flag: { kind: 'json', text: 'false' } } });
      return {
        name: c.name,
        ok: defEv.ok && ovrEv.ok,
        portable: comp.portable,
        compile_diagnostics: comp.diagnostics,
        default_allowed_json: defEv.outputsJson.allowed ?? '',
        override_allowed_json: ovrEv.outputsJson.allowed ?? '',
      };
    }
    case 'universe_ir': {
      const uRes = universeToIr(c.entry!);
      if (!uRes.ok || !uRes.envelope) {
        return {
          name: c.name,
          ok: false,
          portable: false,
          entry: '',
          module_ids: [],
          roundtrip_idempotent: false,
          prod_json: '',
        };
      }
      const stripped = stripIrOrigins(uRes.envelope);
      const wire = serializeIr(stripped);
      const reparsed = parseIr(wire, stripped.entry);
      const roundtripIdempotent =
        reparsed.ok && reparsed.envelope !== undefined && serializeIr(reparsed.envelope) === wire;
      const comp = reparsed.envelope ? compileModel(reparsed.envelope) : undefined;
      const ev = comp?.model ? comp.model.evaluate({ outputs: c.outputs }) : undefined;
      return {
        name: c.name,
        ok: Boolean(comp?.ok && ev?.ok && roundtripIdempotent),
        portable: Boolean(ev?.portable),
        entry: stripped.entry,
        module_ids: stripped.modules.map((mod) => mod.id),
        roundtrip_idempotent: roundtripIdempotent,
        prod_json: ev?.outputsJson.prod ?? '',
      };
    }
    case 'inspect': {
      const srcPath = c.source!;
      const srcRes = sourceToIr(readFileSync(srcPath, 'utf8'), srcPath);
      const comp = srcRes.envelope ? compileModel(srcRes.envelope) : undefined;
      if (!comp?.ok || !comp.model) {
        return { name: c.name, ok: false, summary: null };
      }
      return {
        name: c.name,
        ok: true,
        summary: comp.model.inspect(),
      };
    }
    case 'parse_ir_raw': {
      const res = parseIr(c.raw!, c.file);
      return {
        name: c.name,
        ok: res.ok,
        diagnostics: res.diagnostics,
      };
    }
    case 'compile_raw': {
      const parsed = parseIr(c.raw!, c.file);
      if (!parsed.ok || !parsed.envelope) {
        return {
          name: c.name,
          ok: false,
          portable: false,
          permitted_ok: false,
          permitted_portable: false,
          diagnostics: parsed.diagnostics,
        };
      }
      const denied = compileModel(parsed.envelope);
      const permitted = compileModel(parsed.envelope, { allowExtensions: ['host.db'] });
      return {
        name: c.name,
        ok: denied.ok,
        portable: denied.portable,
        permitted_ok: permitted.ok,
        permitted_portable: permitted.portable,
        diagnostics: denied.diagnostics,
      };
    }
    default:
      throw new Error(`unknown IR corpus op: ${c.op} (${c.name})`);
  }
}

export function runCase(c: Case): Answer {
  return normalize(runCaseRaw(c)) as Answer;
}

/** Run every case in tests/ir/cases.json from the repository root. */
export async function runAll(): Promise<{ cases: Case[]; answers: Answer[] }> {
  process.chdir(root);
  await initParser();
  const cases: Case[] = JSON.parse(readFileSync('tests/ir/cases.json', 'utf8'));
  const answers = cases.map((c) => runCase(c));
  return { cases, answers };
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  console.log(JSON.stringify((await runAll()).answers, null, 2));
}
