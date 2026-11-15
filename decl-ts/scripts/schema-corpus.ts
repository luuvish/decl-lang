/**
 * Reference driver for `tests/schema/cases.json` covering all six Stage 2
 * parity categories (design doc `07_stage2_schema_integration.md` §6).
 */
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  Assert,
  Diagnostic,
  Expr,
  SchemaError,
  SchemaLossError,
  Type,
  TypeCompiler,
  When,
  compileModel,
  ctx,
  e,
  exportHybridBundle,
  fromJsonSchema,
  initParser,
  normalizeEnvelope,
  resolveRef,
  serializeIr,
  sourceToIr,
  std,
  toJsonSchema,
  tpl,
} from '../src/index.ts';

export type Case = {
  name: string;
  op: string;
  source?: string;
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

function collectExprKinds(node: unknown, out: Set<string>): void {
  if (Array.isArray(node)) {
    for (const it of node) collectExprKinds(it, out);
    return;
  }
  if (node && typeof node === 'object') {
    const rec = node as Record<string, unknown>;
    if (typeof rec.e === 'string') out.add(rec.e);
    for (const val of Object.values(rec)) collectExprKinds(val, out);
  }
}

function runIrConvergenceServiceGraph(c: Case): Answer {
  const declSrc = readFileSync(c.source!, 'utf8');
  const declIr = sourceToIr(declSrc, c.source);
  assert.equal(declIr.ok, true);
  const declModel = compileModel(declIr.envelope!);
  assert.equal(declModel.ok, true);

  const Port = Type.Integer({ minimum: 1, maximum: 65535, name: 'Port' });
  const LinkRef = Type.RefType('Link');
  const HighReplicas = Diagnostic('high_replicas', [{ name: 'replicas', type: Type.Integer() }], {
    severity: 'warn',
    message: ({ replicas }) => tpl`replica count ${replicas} exceeds 16`,
  });
  const SelfLink = Diagnostic('self_link', [{ name: 'host', type: Type.String() }], {
    severity: 'error',
    message: ({ host }) => tpl`self link on ${host}`,
  });
  const Service = Type.Object(
    {
      host: Type.String(),
      port: Port,
      replicas: Type.Default(Type.Integer({ minimum: 1 }), 1),
    },
    ($) => ({
      derived: {
        endpoint: [Type.String(), tpl`${$.host}:${$.port}`],
        inbound_count: [Type.Integer(), std.array.count(ctx.referrers(LinkRef, 'target'))],
        weight: [Type.Number(), std.float.of($.replicas)],
      },
      asserts: [Assert('scaled', $.replicas.le(16), { diag: HighReplicas($.replicas) })],
    }),
    { name: 'Service' },
  );
  const Link = Type.Object(
    {
      source: Type.Ref(Service),
      target: Type.Ref(Service),
    },
    ($) => ({
      asserts: [
        Assert('different_services', $.source.ne($.target), {
          diag: SelfLink($.source.prop('host')),
        }),
      ],
    }),
    { name: 'Link' },
  );
  const Topology = Type.Object(
    {
      services: Type.Array(Service),
      links: Type.Array(Link),
      big_id: Type.Default(Type.BigInt(), 9007199254740993n),
      ratio: Type.Default(Type.Number(), 6.0),
    },
    { name: 'Topology' },
  );

  const schema = TypeCompiler.compile({
    diagnostics: [HighReplicas, SelfLink],
    root: Topology,
  });

  const validJson =
    '{"services":[{"host":"edge.internal","port":8443,"replicas":4},{"host":"cache.internal","port":6379,"replicas":2}],"links":[{"source":"$.services[0]","target":"$.services[1]"}]}';
  const selfLinkJson =
    '{"services":[{"host":"api.internal","port":8080,"replicas":2}],"links":[{"source":"$.services[0]","target":"$.services[0]"}]}';
  const warnJson = '{"services":[{"host":"api.internal","port":8080,"replicas":24}],"links":[]}';

  const declValid = declModel.model!.validate({ topology: { kind: 'json', text: validJson } });
  const schValid = schema.safeParseJson(validJson);
  const declSelf = declModel.model!.validate({ topology: { kind: 'json', text: selfLinkJson } });
  const schSelf = schema.safeParseJson(selfLinkJson);
  const declWarn = declModel.model!.validate({ topology: { kind: 'json', text: warnJson } });
  const schWarn = schema.safeParseJson(warnJson);

  return {
    name: c.name,
    ir_valid_diags: TypeCompiler.validateIr(schema.toIr()).length,
    compile_diags: schema.model().check().length,
    valid_matches_decl:
      declValid.ok === schValid.ok && schValid.issues.length === declValid.diagnostics.length,
    self_link_matches_decl:
      declSelf.ok === schSelf.ok &&
      declSelf.diagnostics.map((d) => `${d.code}:${d.message}`).join('|') ===
        schSelf.issues.map((i) => `${i.code}:${i.message}`).join('|'),
    warn_matches_decl:
      declWarn.ok === schWarn.ok &&
      declWarn.diagnostics.map((d) => `${d.code}:${d.severity}:${d.message}`).join('|') ===
        schWarn.issues.map((i) => `${i.code}:${i.severity}:${i.message}`).join('|'),
    self_link_issues: schSelf.issues,
    warn_issues: schWarn.issues,
  };
}

function runIrConvergenceAll20ExprKinds(c: Case): Answer {
  const Item = Type.Object({ name: Type.String(), score: Type.Integer() }, { name: 'Item' });
  const Holder = Type.Object({ target: Type.Ref(Item) }, { name: 'Holder' });
  // Exercise every single one of the 20 `IrExpr` variants through Tiers 0–2
  const HolderType = Type.RefType('Holder');
  const AllExprs = Type.Object(
    {
      item: Item,
      optItem: Type.Optional(Item),
      tagVal: Type.Union([Type.String(), Type.Integer()]),
      list: Type.Array(Type.Integer()),
      holder: HolderType,
    },
    ($) => {
      const tier2SpreadObj = Expr.fromIr(
        e.obj([e.objSpread(e.name('item')), e.kv('extra', e.bool(true))]),
      );
      const tier2SpreadArr = Expr.fromIr(e.arr([e.arrItem(e.name('list'), true), e.int(99n)]));
      const tier2Pattern = Expr.fromIr<boolean>(
        e.bin('matches', e.member(e.name('item'), 'name'), e.pattern('^[a-z]+$')),
      );
      const tier2Quantity = Expr.fromIr(e.quantity(500, 'ms'));
      return {
        derived: {
          d_lit: Expr.str('ok'),
          d_qty: tier2Quantity,
          d_tpl: tpl`name=${$.item.prop('name')}`,
          d_ctx_path_len: std.string.length(ctx.path),
          d_referrers_cnt: std.array.count(ctx.referrers(HolderType, 'target')),
          d_obj_spread: tier2SpreadObj,
          d_arr_spread: tier2SpreadArr,
          d_comp: $.list.select((x) => x.mul(2), { where: (x) => x.gt(0), as: 'it' }),
          d_mapcomp: $.list.toMap(
            (x) => tpl`k_${x}`,
            (x) => x.add(1),
            { as: 'm' },
          ),
          d_bin_un: $.item.prop('score').neg().add(10),
          d_if: $.item.prop('score').gt(0).ifThenElse('pos', 'nonpos'),
          d_lambda_call: std.array.all($.list, (x) => x.ge(0)),
          d_member_safe: $.optItem.optProp('name').coalesce('absent'),
          d_index: $.list.at(0),
          d_with: $.item.with({ score: $.item.prop('score').add(1) }),
          d_pattern_match: tier2Pattern,
          d_match: Expr.match($.tagVal, [
            Expr.arm(Type.String(), (s) => s),
            Expr.otherwise((n) => tpl`num=${n}`),
          ]),
        },
        asserts: [Assert('score_nonneg', $.item.prop('score').ge(0))],
      };
    },
    { name: 'AllExprs' },
  );

  // Need to ensure Holder is part of schema types cleanly
  const schema = TypeCompiler.compile({
    types: { Holder },
    root: AllExprs,
  });
  const kindsSet = new Set<string>();
  collectExprKinds(schema.toIr(), kindsSet);
  const presentKinds = [...kindsSet].sort();

  const parsed = schema.safeParse({
    item: { name: 'alpha', score: 5 },
    tagVal: 7,
    list: [1, 2],
    holder: { target: '$.item' },
  });
  assert.equal(parsed.ok, true, JSON.stringify(parsed));

  return {
    name: c.name,
    compile_diags: schema.model().check().length,
    kinds_count: presentKinds.length,
    present_kinds: presentKinds,
    eval_ok: parsed.ok,
    d_lit: parsed.value.d_lit,
    d_qty: parsed.value.d_qty,
    d_tpl: parsed.value.d_tpl,
    d_ctx_path_len: parsed.value.d_ctx_path_len,
    d_referrers_cnt: parsed.value.d_referrers_cnt,
    d_arr_spread: parsed.value.d_arr_spread,
    d_comp: parsed.value.d_comp,
    d_mapcomp: parsed.value.d_mapcomp,
    d_bin_un: parsed.value.d_bin_un,
    d_if: parsed.value.d_if,
    d_lambda_call: parsed.value.d_lambda_call,
    d_index: parsed.value.d_index,
    d_with: parsed.value.d_with,
    d_pattern_match: parsed.value.d_pattern_match,
    d_match: parsed.value.d_match,
  };
}

function runAutoVsCoreParity(c: Case): Answer {
  const HostConfig = Type.Object(
    {
      name: Type.String({ pattern: '^[a-z][a-z0-9-]{1,15}$' }),
      port: Type.Integer({ minimum: 1, maximum: 65535 }),
      tags: Type.Array(Type.String(), { minItems: 1, maxItems: 3 }),
      labels: Type.Map(Type.String(), Type.String()),
      mode: Type.Enum(['dev', 'prod']),
      note: Type.Nullable(Type.String()),
      alias: Type.Optional(Type.String()),
    },
    { name: 'HostConfig' },
  );
  const compiled = TypeCompiler.compile(HostConfig);
  const cases: { label: string; kind: 'obj' | 'json'; payload: unknown }[] = [
    {
      label: 'valid',
      kind: 'obj',
      payload: {
        name: 'api-01',
        port: 8443,
        tags: ['edge'],
        labels: { env: 'prod' },
        mode: 'prod',
        note: null,
      },
    },
    {
      label: 'missing_required',
      kind: 'obj',
      payload: {
        port: 8443,
        tags: ['edge'],
        labels: {},
        mode: 'dev',
        note: 'ok',
      },
    },
    {
      label: 'extra_field',
      kind: 'obj',
      payload: {
        name: 'api-01',
        port: 8443,
        tags: ['edge'],
        labels: {},
        mode: 'dev',
        note: null,
        unknown: 1,
      },
    },
    {
      label: 'pattern_and_range',
      kind: 'obj',
      payload: {
        name: 'INVALID',
        port: 70000,
        tags: [],
        labels: {},
        mode: 'staging',
        note: 123,
      },
    },
    {
      label: 'malformed_json',
      kind: 'json',
      payload: '{bad',
    },
    {
      label: 'unsafe_int_json',
      kind: 'json',
      payload:
        '{"name":"api-01","port":9007199254740993,"tags":["a"],"labels":{},"mode":"dev","note":null}',
    },
  ];

  const results = cases.map((tc) => {
    const autoRes =
      tc.kind === 'json'
        ? compiled.safeParseJson(tc.payload as string, { engineMode: 'auto' })
        : compiled.safeParse(tc.payload, { engineMode: 'auto' });
    const coreRes =
      tc.kind === 'json'
        ? compiled.safeParseJson(tc.payload as string, { engineMode: 'core' })
        : compiled.safeParse(tc.payload, { engineMode: 'core' });
    const same =
      JSON.stringify(normalizeValue(autoRes)) === JSON.stringify(normalizeValue(coreRes));
    return {
      label: tc.label,
      matches_core: same,
      ok: autoRes.ok,
      issues: autoRes.issues,
    };
  });

  return {
    name: c.name,
    is_pure_structural: compiled.isPureStructural,
    all_match_core: results.every((r) => r.matches_core),
    results,
  };
}

function runBoundaryPrecision(c: Case): Answer {
  const Boundary = Type.Object(
    {
      host: Type.String({ description: 'Service hostname' }),
      opt: Type.Optional(Type.String()),
      nullable: Type.Nullable(Type.String()),
      dfltLit: Type.Default(Type.String(), 'auto'),
      dfltExpr: Type.Default(Type.String(), Expr.name('host')),
      big: Type.BigInt({ description: '64-bit trace ID' }),
      intField: Type.Integer(),
      ratio: Type.Number(),
      timeout: Type.Quantity('Time', { deprecated: true }),
    },
    { name: 'Boundary', description: 'Boundary precision schema' },
  );
  const compiled = TypeCompiler.compile(Boundary);
  const okJson =
    '{"host":"db.internal","nullable":null,"big":9007199254740993,"intField":42,"ratio":6,"timeout":{"value":1500,"unit":"ms"}}';
  const okParsed = compiled.parseJson(okJson);
  const hasOptKey = Object.prototype.hasOwnProperty.call(okParsed, 'opt');

  const floatLexemeForIntJson =
    '{"host":"db.internal","nullable":null,"big":9007199254740993,"intField":6.0,"ratio":1.5,"timeout":{"value":1,"unit":"s"}}';
  const floatForIntRes = compiled.safeParseJson(floatLexemeForIntJson);

  const badUnitRes = compiled.safeParse({
    host: 'db.internal',
    nullable: 'set',
    big: 1n,
    intField: 1,
    ratio: 1.5,
    timeout: { value: 5, unit: 'm' },
  });

  const jsExport = toJsonSchema(compiled);
  const irStr = serializeIr(normalizeEnvelope(compiled.toIr()));

  return {
    name: c.name,
    ok: true,
    has_opt_key: hasOptKey,
    nullable: okParsed.nullable,
    dflt_lit: okParsed.dfltLit,
    dflt_expr: okParsed.dfltExpr,
    big_str: okParsed.big.toString(),
    ratio_from_int_lexeme: okParsed.ratio,
    timeout_normalized: okParsed.timeout,
    float_for_int_ok: floatForIntRes.ok,
    float_for_int_codes: floatForIntRes.issues.map((i) => i.code),
    bad_unit_ok: badUnitRes.ok,
    bad_unit_codes: badUnitRes.issues.map((i) => i.code),
    has_doc_annotation: irStr.includes('"Service hostname"'),
    has_deprecated_annotation: irStr.includes('"deprecated"'),
    json_schema_doc: (jsExport.schema.$defs as Record<string, Record<string, unknown>>).Boundary
      .description,
    json_schema_deprecated: (
      (jsExport.schema.$defs as Record<string, Record<string, unknown>>).Boundary
        .properties as Record<string, Record<string, unknown>>
    ).timeout.deprecated,
  };
}

function buildServiceGraphSchema() {
  const LinkRef = Type.RefType('Link');
  const UnusedWarn = Diagnostic('unused_service', [{ name: 'host', type: Type.String() }], {
    severity: 'warn',
    message: ({ host }) => tpl`service ${host} has zero inbound links`,
  });
  const Service = Type.Object(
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
      hidden: {
        _slug: tpl`${$.host}:${$.port}`,
      },
      asserts: [
        Assert('referenced', std.array.count(ctx.referrers(LinkRef, 'target')).ge(1), {
          diag: UnusedWarn($.host),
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
  const Link = Type.Object(
    {
      source: Type.Ref(Service),
      target: Type.Ref(Service),
    },
    ($) => ({
      asserts: [Assert('no_self_loop', $.source.ne($.target), { message: 'self-loop disallowed' })],
    }),
    { name: 'Link' },
  );
  const Topology = Type.Object(
    {
      services: Type.Map(Type.String(), Service),
      links: Type.Array(Link),
    },
    { name: 'Topology' },
  );
  return TypeCompiler.compile({ diagnostics: [UnusedWarn], root: Topology });
}

function runServiceGraphValidation(c: Case): Answer {
  const compiled = buildServiceGraphSchema();

  const cycleValid = compiled.safeParse({
    services: {
      api: { host: 'api.local', port: 8443, tls: true },
      db: { host: 'db.local', port: 5432 },
    },
    links: [
      { source: '$.services["api"]', target: '$.services["db"]' },
      { source: '$.services["db"]', target: '$.services["api"]' },
    ],
  });
  const unrefWarn = compiled.safeParse({
    services: {
      api: { host: 'api.local', port: 8080 },
      db: { host: 'db.local', port: 5432 },
    },
    links: [{ source: '$.services["api"]', target: '$.services["db"]' }],
  });
  const danglingRef = compiled.safeParse({
    services: { api: { host: 'api.local', port: 8080 } },
    links: [{ source: '$.services["api"]', target: '$.services["missing"]' }],
  });
  const wrongTypeRef = compiled.safeParse({
    services: { api: { host: 'api.local', port: 8080 } },
    links: [{ source: '$.services["api"]', target: '$.links[0]' }],
  });
  const selfAndTlsErr = compiled.safeParse({
    services: {
      api: { host: 'api.local', port: 80, tls: true },
    },
    links: [{ source: '$.services["api"]', target: '$.services["api"]' }],
  });
  const derivedMismatch = compiled.safeParse({
    services: {
      api: { host: 'api.local', port: 8080, url: 'http://wrong:8080' },
    },
    links: [{ source: '$.services["api"]', target: '$.services["api"]' }],
  });
  const hiddenSupplied = compiled.safeParse({
    services: {
      api: { host: 'api.local', port: 8080, _slug: 'leak' },
    },
    links: [],
  });
  const strictStd = compiled.withStandardOptions({ failOnWarn: true });
  const stdWarnBlocked = strictStd['~standard'].validate({
    services: {
      api: { host: 'api.local', port: 8080 },
      db: { host: 'db.local', port: 5432 },
    },
    links: [{ source: '$.services["api"]', target: '$.services["db"]' }],
  });

  return {
    name: c.name,
    cycle_ok: cycleValid.ok,
    cycle_warnings: cycleValid.warnings.length,
    resolved_target_host: cycleValid.ok
      ? resolveRef(cycleValid.value, cycleValid.value.links[0].target)?.host
      : undefined,
    unref_ok: unrefWarn.ok,
    unref_warnings: unrefWarn.warnings,
    dangling_ok: danglingRef.ok,
    dangling_issues: danglingRef.issues,
    wrong_type_ok: wrongTypeRef.ok,
    wrong_type_issues: wrongTypeRef.issues,
    self_tls_ok: selfAndTlsErr.ok,
    self_tls_issues: selfAndTlsErr.issues,
    derived_mismatch_codes: derivedMismatch.issues.map((i) => i.code),
    hidden_supplied_codes: hiddenSupplied.issues.map((i) => i.code),
    fail_on_warn_has_issues: Boolean(stdWarnBlocked.issues && stdWarnBlocked.issues.length > 0),
  };
}

function runJsonSchemaRoundtripAndLosses(c: Case): Answer {
  const LinkRef = Type.RefType('Link');
  const Target = Type.Object(
    {
      name: Type.String({ description: 'Target name' }),
      port: Type.Integer({ minimum: 1, maximum: 65535 }),
      count: Type.Integer(),
      tags: Type.Uint(),
      latency: Type.Quantity('Time'),
      dfltDyn: Type.Default(Type.String(), tpl`node-${Expr.name('name')}`),
    },
    ($) => ({
      derived: {
        label: [Type.String(), tpl`${$.name}:${$.port}`],
      },
      hidden: {
        _secret: Expr.str('hidden'),
      },
      asserts: [Assert('nonempty_name', std.string.length($.name).ge(1))],
      when: [When($.port.eq(443), [Assert('prod_name', $.name.ne('dev'))])],
    }),
    { name: 'Target' },
  );
  const Link = Type.Object({ refTo: Type.Ref(Target) }, { name: 'Link' });
  const Root = Type.Object(
    {
      items: Type.Array(Target),
      links: Type.Array(Link),
      refsBack: Type.Default(Type.Integer(), std.array.count(ctx.referrers(LinkRef, 'refTo'))),
    },
    { name: 'Root' },
  );

  const compiled = TypeCompiler.compile(Root);
  const inputJs = toJsonSchema(compiled, { boundary: 'input', lossPolicy: 'report' });
  const outputJs = toJsonSchema(compiled, { boundary: 'output', lossPolicy: 'report' });
  const strIntJs = toJsonSchema(compiled, {
    boundary: 'input',
    lossPolicy: 'report',
    bigintJson: 'string-pattern',
  });

  let strictThrew = false;
  try {
    toJsonSchema(compiled, { lossPolicy: 'strict' });
  } catch (err) {
    strictThrew = err instanceof SchemaLossError;
  }

  const embedded = toJsonSchema(compiled, { lossPolicy: 'embed' });
  const back = fromJsonSchema(embedded.schema);
  const origNorm = serializeIr(normalizeEnvelope(compiled.toIr()));
  const backNorm = serializeIr(normalizeEnvelope(back.model.envelope));

  const sampleJson =
    '{"items":[{"name":"dev","port":443,"count":10,"tags":2,"latency":{"value":25,"unit":"ms"}}],"links":[{"refTo":"$.items[0]"}]}';
  const origVal = compiled.safeParseJson(sampleJson);
  const backVal = back.model.validate({ __value: { kind: 'json', text: sampleJson } });

  const bundle = exportHybridBundle(compiled);

  const targetDefs = (inputJs.schema.$defs as Record<string, Record<string, unknown>>).Target;
  const targetDefsOut = (outputJs.schema.$defs as Record<string, Record<string, unknown>>).Target;
  const lossKinds = [...new Set(inputJs.losses.map((l) => l.kind))];
  const strLossKinds = [...new Set(strIntJs.losses.map((l) => l.kind))];

  return {
    name: c.name,
    schema_uri: inputJs.schema.$schema,
    fidelity: inputJs.fidelity,
    input_derived_read_only: (targetDefs.properties as Record<string, Record<string, unknown>>)
      .label.readOnly,
    input_required: targetDefs.required,
    output_required: targetDefsOut.required,
    hidden_omitted: !('_secret' in (targetDefs.properties as object)),
    loss_kinds: lossKinds,
    string_pattern_eliminates_int64:
      lossKinds.includes('int64_precision') && !strLossKinds.includes('int64_precision'),
    strict_threw: strictThrew,
    embed_roundtrip_fidelity: back.fidelity,
    embed_roundtrip_losses: back.losses.length,
    embed_ir_identical: origNorm === backNorm,
    embed_eval_matches:
      origVal.ok === backVal.ok &&
      origVal.issues.map((i) => `${i.code}:${i.message}`).join('|') ===
        backVal.diagnostics.map((d) => `${d.code}:${d.message}`).join('|'),
    hybrid_bundle_matches:
      serializeIr(bundle.ir) === serializeIr(compiled.toIr()) &&
      bundle.jsonSchema['x-decl-version'] === '1.0',
  };
}

function runJsonSchemaForeignImport(c: Case): Answer {
  const pureForeign: Record<string, unknown> = {
    $schema: 'https://json-schema.org/draft/2020-12/schema',
    type: 'object',
    properties: {
      name: { type: 'string', pattern: '^[a-z]+$', minLength: 2 },
      port: { type: 'integer', minimum: 1, maximum: 65535 },
      role: { enum: ['admin', 'user'] },
      tls: { type: 'boolean', default: true },
    },
    required: ['name', 'port'],
    additionalProperties: false,
  };
  const pureRes = fromJsonSchema(pureForeign);
  const pureOk = pureRes.model.validate({
    __value: { kind: 'json', text: '{"name":"api","port":443}' },
  });
  const pureBad = pureRes.model.validate({
    __value: { kind: 'json', text: '{"name":"a","port":90000,"role":"guest"}' },
  });

  const lossyForeign: Record<string, unknown> = {
    $schema: 'https://json-schema.org/draft/2020-12/schema',
    type: 'object',
    properties: {
      badRegex: { type: 'string', pattern: '^(?=foo)\\1+$' },
      choice: { oneOf: [{ type: 'string' }, { type: 'integer' }] },
      guarded: { if: { type: 'string' }, then: { minLength: 2 } },
      disallowed: { not: { type: 'null' } },
    },
    required: ['badRegex'],
  };
  const lossyRes = fromJsonSchema(lossyForeign, { lossPolicy: 'report' });
  let strictThrew = false;
  let strictKinds: string[] = [];
  try {
    fromJsonSchema(lossyForeign, { lossPolicy: 'strict' });
  } catch (err) {
    if (err instanceof SchemaLossError) {
      strictThrew = true;
      strictKinds = err.losses.map((l) => l.kind);
    }
  }

  return {
    name: c.name,
    pure_fidelity: pureRes.fidelity,
    pure_losses: pureRes.losses.length,
    pure_ok: pureOk.ok,
    pure_bad_ok: pureBad.ok,
    pure_bad_count: pureBad.diagnostics.length,
    lossy_fidelity: lossyRes.fidelity,
    lossy_losses: lossyRes.losses,
    strict_threw: strictThrew,
    strict_kinds: strictKinds,
  };
}

function runDependencyGraphs(c: Case): Answer {
  const compiled = buildServiceGraphSchema();
  const staticGraph = compiled.dependencies();
  const linkTargetDependents = compiled.dependentsOf('Link.target', { transitive: true });
  const referencedDeps = compiled.depsOf('Service#referenced', { transitive: true });
  const serviceUrlDeps = compiled.depsOf('Service.url');

  const tlsOnTrace = compiled.traceDependenciesJson(
    '{"services":{"api":{"host":"api.local","port":80,"tls":true},"db":{"host":"db.local","port":5432,"tls":false}},"links":[{"source":"$.services[\\"api\\"]","target":"$.services[\\"db\\"]"}]}',
  );
  const tlsOffTrace = compiled.traceDependenciesJson(
    '{"services":{"api":{"host":"api.local","port":80,"tls":false},"db":{"host":"db.local","port":5432,"tls":false}},"links":[{"source":"$.services[\\"api\\"]","target":"$.services[\\"db\\"]"}]}',
  );

  return {
    name: c.name,
    static_has_referrers_edge: linkTargetDependents.includes('Service#referenced'),
    link_target_dependents_transitive: linkTargetDependents,
    service_referenced_deps_transitive: referencedDeps,
    service_url_deps: serviceUrlDeps,
    static_node_count: Object.keys(staticGraph.nodes).length,
    tls_on_ok: tlsOnTrace.ok,
    tls_on_constraints: tlsOnTrace.constraints,
    tls_on_inbound_db: tlsOnTrace.inboundRefs['$.services["db"]'],
    tls_on_reverse_db_port: tlsOnTrace.reverse['$.services["db"].port'],
    tls_on_reverse_api_port: tlsOnTrace.reverse['$.services["api"].port'],
    tls_off_ok: tlsOffTrace.ok,
    tls_off_skipped_constraint: tlsOffTrace.constraints.find(
      (ct) => ct.instance === '$.services["api"]' && ct.name === 'tls_port',
    ),
  };
}

function buildMoltarFixture(open: boolean) {
  return TypeCompiler.compile(
    Type.Object(
      {
        number: Type.Number(),
        negNumber: Type.Number(),
        maxNumber: Type.Number(),
        string: Type.String(),
        longString: Type.String(),
        boolean: Type.Boolean(),
        deeplyNested: Type.Object(
          {
            foo: Type.String(),
            num: Type.Number(),
            bool: Type.Boolean(),
          },
          { name: 'DeeplyNested', additionalProperties: open },
        ),
      },
      { name: 'Fixture', additionalProperties: open },
    ),
  );
}

function captureAssertIssues(fn: () => void): unknown[] {
  try {
    fn();
    return [];
  } catch (err) {
    if (err instanceof SchemaError) return err.issues;
    throw err;
  }
}

function runMoltarModes(c: Case): Answer {
  const loose = buildMoltarFixture(true);
  const strict = buildMoltarFixture(false);

  const validExact = {
    number: 1.25,
    negNumber: -3.5,
    maxNumber: 99.75,
    string: 'alpha',
    longString: 'omega-long',
    boolean: true,
    deeplyNested: { foo: 'bar', num: 0.5, bool: false },
  };
  const validExtra = {
    number: 1.25,
    negNumber: -3.5,
    maxNumber: 99.75,
    string: 'alpha',
    longString: 'omega-long',
    boolean: true,
    deeplyNested: { foo: 'bar', num: 0.5, bool: false, extraNested: 42 },
    extraRoot: 'keep',
  };
  const invalidWrongType = {
    number: 1.25,
    negNumber: -3.5,
    maxNumber: 99.75,
    string: 'alpha',
    longString: 'omega-long',
    boolean: true,
    deeplyNested: { foo: 'bar', num: 'not-a-number', bool: false },
  };
  const invalidMissingNested = {
    number: 1.25,
    negNumber: -3.5,
    maxNumber: 99.75,
    string: 'alpha',
    longString: 'omega-long',
    boolean: true,
    deeplyNested: { foo: 'bar', num: 0.5 },
  };

  const looseExtraRes = loose.safeParse(validExtra);
  const looseAssertExtraOk = captureAssertIssues(() => loose.assert(validExtra)).length === 0;
  const strictAssertExactOk = captureAssertIssues(() => strict.assert(validExact)).length === 0;

  const sg = buildServiceGraphSchema();
  const sgValid = {
    services: {
      api: { host: 'api.local', port: 8443, tls: true },
      db: { host: 'db.local', port: 5432 },
    },
    links: [
      { source: '$.services["api"]', target: '$.services["db"]' },
      { source: '$.services["db"]', target: '$.services["api"]' },
    ],
  };
  const sgWarn = {
    services: {
      api: { host: 'api.local', port: 8080 },
      db: { host: 'db.local', port: 5432 },
    },
    links: [{ source: '$.services["api"]', target: '$.services["db"]' }],
  };
  const sgErr = {
    services: { api: { host: 'api.local', port: 8080 } },
    links: [{ source: '$.services["api"]', target: '$.services["missing"]' }],
  };
  const sgFailWarn = sg.withStandardOptions({ failOnWarn: true });

  return {
    name: c.name,
    loose_is_pure: loose.isPureStructural,
    strict_is_pure: strict.isPureStructural,
    loose_check_exact: loose.check(validExact),
    loose_check_extra: loose.check(validExtra),
    loose_parse_extra_ok: looseExtraRes.ok,
    loose_extra_root: looseExtraRes.ok ? (looseExtraRes.value as any).extraRoot : undefined,
    loose_extra_nested: looseExtraRes.ok
      ? (looseExtraRes.value as any).deeplyNested.extraNested
      : undefined,
    loose_assert_extra_ok: looseAssertExtraOk,
    strict_check_exact: strict.check(validExact),
    strict_check_extra: strict.check(validExtra),
    strict_check_wrong_type: strict.check(invalidWrongType),
    strict_check_missing: strict.check(invalidMissingNested),
    strict_assert_exact_ok: strictAssertExactOk,
    strict_assert_extra_issues: captureAssertIssues(() => strict.assert(validExtra)),
    strict_assert_wrong_type_issues: captureAssertIssues(() => strict.assert(invalidWrongType)),
    strict_assert_missing_issues: captureAssertIssues(() => strict.assert(invalidMissingNested)),
    strict_core_check_exact: strict.check(validExact, { engineMode: 'core' }),
    strict_core_check_wrong_type: strict.check(invalidWrongType, { engineMode: 'core' }),
    sg_check_valid: sg.check(sgValid),
    sg_check_warn_default: sg.check(sgWarn),
    sg_check_warn_fail: sgFailWarn.check(sgWarn),
    sg_assert_warn_fail_issues: captureAssertIssues(() => sgFailWarn.assert(sgWarn)),
    sg_check_error: sg.check(sgErr),
  };
}

function runCaseRaw(c: Case): Answer {
  switch (c.op) {
    case 'ir_convergence_service_graph':
      return runIrConvergenceServiceGraph(c);
    case 'ir_convergence_all_20_expr_kinds':
      return runIrConvergenceAll20ExprKinds(c);
    case 'auto_vs_core_structural_parity':
      return runAutoVsCoreParity(c);
    case 'boundary_precision':
      return runBoundaryPrecision(c);
    case 'service_graph_validation':
      return runServiceGraphValidation(c);
    case 'json_schema_interop':
      return runJsonSchemaRoundtripAndLosses(c);
    case 'json_schema_foreign_import':
      return runJsonSchemaForeignImport(c);
    case 'dependency_graphs':
      return runDependencyGraphs(c);
    case 'moltar_modes':
      return runMoltarModes(c);
    default:
      throw new Error(`unknown schema corpus op: ${c.op} (${c.name})`);
  }
}

export function runCase(c: Case): Answer {
  return normalizeValue(runCaseRaw(c)) as Answer;
}

/** Run every case in tests/schema/cases.json from the repository root. */
export async function runAll(): Promise<{ cases: Case[]; answers: Answer[] }> {
  process.chdir(root);
  await initParser();
  const cases: Case[] = JSON.parse(readFileSync('tests/schema/cases.json', 'utf8'));
  const answers = cases.map((c) => runCase(c));
  return { cases, answers };
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  console.log(JSON.stringify((await runAll()).answers, null, 2));
}
