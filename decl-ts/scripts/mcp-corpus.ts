import assert from 'node:assert/strict';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  AgentWorkspace,
  Assert,
  Expr,
  McpServerCore,
  Transition,
  Type,
  TypeCompiler,
  computeRuleDelta,
  ctx,
  d,
  e,
  jsonToCoreValue,
  m,
  normalizeToolName,
  parseIr,
  parseTransitionIr,
  serializeIr,
  serializeTransitionIr,
  sha256Hex,
  std,
  t,
  tpl,
  verifyAuditChain,
  type AuthorityPolicy,
  type IrDecl,
  type IrEnvelope,
  type IrMember,
  type ToolSchemaFormat,
  type TransitionIrEnvelope,
} from '../src/core.ts';
import { VERSION } from '../src/version.ts';

export const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');

function scrubMcpServerVersion(line: string | null): string | null {
  if (line === null) return null;
  return line.replaceAll(
    `"serverInfo":{"name":"decl-mcp","version":${JSON.stringify(VERSION)}}`,
    `"serverInfo":{"name":"decl-mcp","version":"<version>"}`,
  );
}

type Answer = Record<string, unknown>;

type ToolCallSpec = {
  tool: string;
  args?: Record<string, unknown>;
  args_json?: string;
  /** Optional subset of top-level result keys for deterministic cross-language host comparison. */
  omit_host_int_fields?: boolean;
};

type McpCase = {
  name: string;
  op:
    | 'tool_definitions'
    | 'alias_normalization'
    | 'tool_calls'
    | 'register_error'
    | 'rule_delta'
    | 'mcp_protocol';
  policy?: AuthorityPolicy;
  formats?: ToolSchemaFormat[];
  raw_names?: string[];
  preload_models?: Record<string, string>;
  preload_transitions?: Record<string, string>;
  calls?: ToolCallSpec[];
  kind?: 'model' | 'schema' | 'transition';
  id?: string;
  artifact_file?: string;
  artifact_json?: string;
  expected_sha256?: string;
  schema_obj?: Record<string, unknown>;
  prev_file?: string;
  prev_json?: string;
  next_file?: string;
  next_json?: string;
  request_lines?: string[];
};

export type McpSessionSpec = {
  name: string;
  description: string;
  args: string[];
  stdin_lines: string[];
  expected_exit: number;
  expected_stdout_lines: string[];
};

function normalizeValue(val: unknown): unknown {
  if (val === null || typeof val !== 'object') return val;
  if (Array.isArray(val)) return val.map((item) => normalizeValue(item));
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(val)) {
    const v = (val as Record<string, unknown>)[key];
    if (v !== undefined) out[key] = normalizeValue(v);
  }
  return out;
}

function buildFabricSchemas() {
  const ServerRefType = Type.RefType('Server');
  const totalAllocated = Expr.name('total_allocated');
  const effectiveLimit = Expr.name('effective_limit');

  const Switch = Type.Object(
    {
      id: Type.String(),
      capacity_gbps: Type.Integer({ minimum: 1, maximum: 10000 }),
      maintenance: Type.Default(Type.Boolean(), false),
    },
    ($) => ({
      derived: {
        total_allocated: [
          Type.Integer(),
          std.array.sum(
            Expr.comp([{ iter: ctx.referrers(ServerRefType, 'uplink'), as: 'srv' }], (srv) =>
              srv.prop('bandwidth_gbps'),
            ),
          ),
        ],
      },
      hidden: {
        internal_tag: [Type.String(), tpl`sw:${$.id}`],
        effective_limit: [Type.Integer(), $.capacity_gbps],
      },
      asserts: [
        Assert('overbooked', totalAllocated.le(effectiveLimit), {
          severity: 'error',
          message: tpl`switch ${$.id} allocated ${totalAllocated} exceeds capacity ${$.capacity_gbps}`,
        }),
        Assert('high_utilization', totalAllocated.mul(10).le($.capacity_gbps.mul(8)), {
          severity: 'warn',
          message: tpl`switch ${$.id} utilization ${totalAllocated}/${$.capacity_gbps} exceeds 80%`,
        }),
      ],
    }),
    { name: 'Switch' },
  );

  const Server = Type.Object(
    {
      id: Type.String(),
      uplink: Type.Ref(Switch),
      bandwidth_gbps: Type.Integer({ minimum: 1, maximum: 4000 }),
      admin_token: Type.Default(Type.String(), ''),
      req_id: Type.Default(Type.BigInt(), 0n),
    },
    { name: 'Server' },
  );

  const Fabric = Type.Object(
    {
      switches: Type.Array(Switch),
      servers: Type.Array(Server),
    },
    { name: 'Fabric' },
  );

  return { Switch, Server, Fabric };
}

function convertSchemaToFabricModel(
  schemaIr: IrEnvelope,
  mutateSwitchType?: (decl: Extract<IrDecl, { d: 'type' }>) => IrDecl,
  extraExtensions: string[] = [],
): IrEnvelope {
  const baseMod = schemaIr.modules[0];
  const declarations: IrDecl[] = [];
  for (const decl of baseMod.declarations) {
    if (decl.d === 'type') {
      const nextDecl =
        decl.name === 'Switch' && mutateSwitchType
          ? mutateSwitchType({ ...decl, exported: true })
          : { ...decl, exported: true };
      declarations.push(nextDecl);
    }
  }
  declarations.push(
    d.type(
      'SwitchReport',
      t.record([
        m.required('id', t.string()),
        m.required('capacity_gbps', t.int()),
        m.required('total_allocated', t.int()),
      ]),
      { exported: true },
    ),
    d.type(
      'ServerReport',
      t.record([
        m.required('id', t.string()),
        m.required('bandwidth_gbps', t.int()),
        m.required('admin_token', t.string()),
        m.required('req_id', t.int()),
      ]),
      { exported: true },
    ),
    d.type(
      'FabricReport',
      t.record([
        m.required('switches', t.array(t.named('SwitchReport'))),
        m.required('servers', t.array(t.named('ServerReport'))),
      ]),
      { exported: true },
    ),
    d.input('fabric', t.named('Fabric')),
    d.output(
      'report',
      t.named('FabricReport'),
      e.obj({
        switches: e.comp(
          e.obj({
            id: e.member(e.name('sw'), 'id'),
            capacity_gbps: e.member(e.name('sw'), 'capacity_gbps'),
            total_allocated: e.member(e.name('sw'), 'total_allocated'),
          }),
          [e.clause('sw', e.member(e.name('fabric'), 'switches'))],
        ),
        servers: e.comp(
          e.obj({
            id: e.member(e.name('srv'), 'id'),
            bandwidth_gbps: e.member(e.name('srv'), 'bandwidth_gbps'),
            admin_token: e.member(e.name('srv'), 'admin_token'),
            req_id: e.member(e.name('srv'), 'req_id'),
          }),
          [e.clause('srv', e.member(e.name('fabric'), 'servers'))],
        ),
      }),
      { exported: true },
    ),
  );
  return {
    ir_version: schemaIr.ir_version,
    entry: 'fabric',
    modules: [
      {
        id: 'fabric',
        declarations,
      },
    ],
    extensions: [...extraExtensions],
  };
}

export function buildFabricFixtures(): {
  fabricIr: IrEnvelope;
  fabricIrText: string;
  fabricSha256: string;
  fabricTransition: TransitionIrEnvelope;
  fabricTransitionText: string;
  fabricTransitionSha256: string;
  strengthenedIrText: string;
  strengthenedSha256: string;
  removedAssertIrText: string;
  downgradedWarnIrText: string;
  widenedRangeIrText: string;
  openedRecordIrText: string;
  extensionIrText: string;
  loosenedFrameTrText: string;
  removedIdentityTrText: string;
} {
  const { Switch, Server, Fabric } = buildFabricSchemas();
  const baseCompiledSchema = TypeCompiler.compile(Fabric);
  const baseSchemaIr = baseCompiledSchema.toIr();

  const fabricIr = convertSchemaToFabricModel(baseSchemaIr);
  const fabricIrText = serializeIr(fabricIr);
  const fabricSha256 = sha256Hex([fabricIrText]);

  // Additive strengthening: adds `min_headroom` without altering existing constraints
  const strengthenedIr = convertSchemaToFabricModel(baseSchemaIr, (swDecl) => {
    if (swDecl.type.k !== 'record') return swDecl;
    const extraAssert: IrMember = {
      m: 'assert',
      name: 'min_headroom',
      cond: e.bin('>=', e.name('capacity_gbps'), e.int(10)),
      tail: {
        t: 'inline',
        severity: 'error',
        template: [{ k: 'text', v: 'switch capacity must be at least 10 Gbps' }],
      },
    };
    return {
      ...swDecl,
      type: {
        ...swDecl.type,
        members: [...swDecl.type.members, extraAssert],
      },
    };
  });
  const strengthenedIrText = serializeIr(strengthenedIr);
  const strengthenedSha256 = sha256Hex([strengthenedIrText]);

  // Weakening 1: remove assert `overbooked`
  const removedAssertIr = convertSchemaToFabricModel(baseSchemaIr, (swDecl) => {
    if (swDecl.type.k !== 'record') return swDecl;
    return {
      ...swDecl,
      type: {
        ...swDecl.type,
        members: swDecl.type.members.filter(
          (mem) => !(mem.m === 'assert' && mem.name === 'overbooked'),
        ),
      },
    };
  });
  const removedAssertIrText = serializeIr(removedAssertIr);

  // Weakening 2: downgrade `overbooked` severity error -> warn
  const downgradedWarnIr = convertSchemaToFabricModel(baseSchemaIr, (swDecl) => {
    if (swDecl.type.k !== 'record') return swDecl;
    return {
      ...swDecl,
      type: {
        ...swDecl.type,
        members: swDecl.type.members.map((mem) =>
          mem.m === 'assert' && mem.name === 'overbooked'
            ? {
                ...mem,
                tail: {
                  t: 'inline' as const,
                  severity: 'warn' as const,
                  template: [{ k: 'text', v: 'downgraded overbooked warning' }],
                },
              }
            : mem,
        ),
      },
    };
  });
  const downgradedWarnIrText = serializeIr(downgradedWarnIr);

  // Weakening 3: widen `capacity_gbps` max 10000 -> 20000
  const widenedRangeIr = convertSchemaToFabricModel(baseSchemaIr, (swDecl) => {
    if (swDecl.type.k !== 'record') return swDecl;
    return {
      ...swDecl,
      type: {
        ...swDecl.type,
        members: swDecl.type.members.map((mem) =>
          mem.m === 'required' && mem.name === 'capacity_gbps'
            ? {
                ...mem,
                type: t.range(1, 20000),
              }
            : mem,
        ),
      },
    };
  });
  const widenedRangeIrText = serializeIr(widenedRangeIr);

  // Weakening 4: open closed record `Switch`
  const openedRecordIr = convertSchemaToFabricModel(baseSchemaIr, (swDecl) => {
    if (swDecl.type.k !== 'record') return swDecl;
    return {
      ...swDecl,
      type: {
        ...swDecl.type,
        open: true,
      },
    };
  });
  const openedRecordIrText = serializeIr(openedRecordIr);

  // Non-portable extension IR
  const extensionIr = convertSchemaToFabricModel(baseSchemaIr, undefined, ['custom.topology.ext']);
  const extensionIrText = serializeIr(extensionIr);

  // Transition contract `fabric_ops`
  const ReassignUplinkEvent = Type.Object(
    {
      type: Type.Literal('reassign_uplink'),
      server_id: Type.String(),
      new_uplink: Type.String(),
    },
    { name: 'ReassignUplinkEvent' },
  );

  const ScaleSwitchEvent = Type.Object(
    {
      type: Type.Literal('scale_switch'),
      switch_id: Type.String(),
      capacity_gbps: Type.Integer(),
    },
    { name: 'ScaleSwitchEvent' },
  );

  const FabricEvent = Type.Union([ReassignUplinkEvent, ScaleSwitchEvent], {
    name: 'FabricEvent',
  });

  const compiledTr = Transition.define({
    name: 'fabric_ops',
    state: Fabric,
    event: FabricEvent,
    types: { Switch, Server, Fabric, ReassignUplinkEvent, ScaleSwitchEvent, FabricEvent },
    identities: [
      Transition.identity(Switch, ['id'], { scope: 'universe' }),
      Transition.identity(Server, ['id'], { scope: 'universe' }),
    ],
    entityInvariants: [
      Transition.immutable(Switch, ['id'], { name: 'stable_switch_id' }),
      Transition.immutable(Server, ['id'], { name: 'stable_server_id' }),
    ],
    transitions: {
      reassign_uplink: Transition.relation({
        tagField: 'type',
        tagValue: 'reassign_uplink',
        event: ReassignUplinkEvent,
        preconditions: ({ event, before_entities }) => [
          Assert('server_exists', Expr.in(event.server_id, before_entities.Server)),
        ],
        frame: {
          default: 'preserve_unmentioned',
          mutableEntities: [
            {
              type: Server,
              keysExpr: ({ event }) => Expr.arr([event.server_id]),
              fields: ['uplink'],
            },
            {
              type: Switch,
              fields: ['total_allocated'],
            },
          ],
          forbidAdd: [Switch, Server],
          forbidRemove: [Switch, Server],
        },
        postconditions: ({ before, after }) => [
          Assert(
            'switch_count_conserved',
            std.array.count(after.switches).eq(std.array.count(before.switches)),
          ),
          Assert(
            'server_count_conserved',
            std.array.count(after.servers).eq(std.array.count(before.servers)),
          ),
        ],
      }),
      scale_switch: Transition.fn({
        tagField: 'type',
        tagValue: 'scale_switch',
        event: ScaleSwitchEvent,
        preconditions: ({ event, before_entities }) => [
          Assert('switch_exists', Expr.in(event.switch_id, before_entities.Switch)),
          Assert('positive_capacity', event.capacity_gbps.ge(1)),
        ],
        compute: ({ before, event }) =>
          Expr.with(before, {
            switches: Expr.comp([{ iter: before.switches, as: 'sw' }], (sw) =>
              Expr.if(
                sw.prop('id').eq(event.switch_id),
                Expr.with(sw, { capacity_gbps: event.capacity_gbps }),
                sw,
              ),
            ),
          }),
      }),
    },
  });

  const fabricTransition = compiledTr.toIr();
  const fabricTransitionText = serializeTransitionIr(fabricTransition);
  const fabricTransitionSha256 = sha256Hex([fabricTransitionText]);

  // Weakened transition IR variants
  const loosenedFrameTr: TransitionIrEnvelope = {
    ...fabricTransition,
    transitions: fabricTransition.transitions.map((tr) =>
      tr.name === 'reassign_uplink'
        ? {
            ...tr,
            frame: {
              default: 'allow_all',
              mutable_entities: [],
              mutable_paths: [],
              forbid_add: [],
              forbid_remove: [],
            },
          }
        : tr,
    ),
  };
  const loosenedFrameTrText = serializeTransitionIr(loosenedFrameTr);

  const removedIdentityTr: TransitionIrEnvelope = {
    ...fabricTransition,
    identities: fabricTransition.identities.filter((id) => id.type !== 'Server'),
  };
  const removedIdentityTrText = serializeTransitionIr(removedIdentityTr);

  return {
    fabricIr,
    fabricIrText,
    fabricSha256,
    fabricTransition,
    fabricTransitionText,
    fabricTransitionSha256,
    strengthenedIrText,
    strengthenedSha256,
    removedAssertIrText,
    downgradedWarnIrText,
    widenedRangeIrText,
    openedRecordIrText,
    extensionIrText,
    loosenedFrameTrText,
    removedIdentityTrText,
  };
}

function makeFabricStates() {
  const validFabric = {
    switches: [
      { id: 'sw-a', capacity_gbps: 100 },
      { id: 'sw-b', capacity_gbps: 100 },
    ],
    servers: [
      { id: 'srv-1', uplink: '$.switches[0]', bandwidth_gbps: 30 },
      { id: 'srv-2', uplink: '$.switches[0]', bandwidth_gbps: 30 },
      { id: 'srv-3', uplink: '$.switches[0]', bandwidth_gbps: 20 },
    ],
  };

  // sw-a utilization = 90/100 (>80%) -> high_utilization warning, no errors
  const warnFabric = {
    switches: [
      { id: 'sw-a', capacity_gbps: 100 },
      { id: 'sw-b', capacity_gbps: 100 },
    ],
    servers: [
      { id: 'srv-1', uplink: '$.switches[0]', bandwidth_gbps: 50 },
      { id: 'srv-2', uplink: '$.switches[0]', bandwidth_gbps: 40 },
      { id: 'srv-3', uplink: '$.switches[1]', bandwidth_gbps: 50 },
    ],
  };

  // sw-a allocated = 120 > capacity 100 -> error (`overbooked`) + warn (`high_utilization`)
  const overbookedFabric = {
    switches: [
      { id: 'sw-a', capacity_gbps: 100 },
      { id: 'sw-b', capacity_gbps: 100 },
    ],
    servers: [
      { id: 'srv-1', uplink: '$.switches[0]', bandwidth_gbps: 40 },
      { id: 'srv-2', uplink: '$.switches[0]', bandwidth_gbps: 40 },
      { id: 'srv-3', uplink: '$.switches[0]', bandwidth_gbps: 40 },
    ],
  };

  // repaired by moving srv-3 uplink from $.switches[0] to $.switches[1] (validFabric -> repairedFabric)
  const repairedFabric = {
    switches: [
      { id: 'sw-a', capacity_gbps: 100 },
      { id: 'sw-b', capacity_gbps: 100 },
    ],
    servers: [
      { id: 'srv-1', uplink: '$.switches[0]', bandwidth_gbps: 30 },
      { id: 'srv-2', uplink: '$.switches[0]', bandwidth_gbps: 30 },
      { id: 'srv-3', uplink: '$.switches[1]', bandwidth_gbps: 20 },
    ],
  };

  const reassignEvent = {
    type: 'reassign_uplink',
    server_id: 'srv-3',
    new_uplink: '$.switches[1]',
  };

  const unauthorizedDeleteFabric = {
    switches: [{ id: 'sw-a', capacity_gbps: 100 }],
    servers: [
      { id: 'srv-1', uplink: '$.switches[0]', bandwidth_gbps: 30 },
      { id: 'srv-2', uplink: '$.switches[0]', bandwidth_gbps: 30 },
    ],
  };

  // Secret redaction input
  const secretFabric = {
    switches: [{ id: 'sw-a', capacity_gbps: 100 }],
    servers: [
      {
        id: 'srv-1',
        uplink: '$.switches[0]',
        bandwidth_gbps: 40,
        admin_token: 'super-secret-token-value',
      },
    ],
  };

  // BigInt (> 2^53 - 1) lossless JSON input
  const bigIntInputJson = JSON.stringify({
    fabric: {
      switches: [{ id: 'sw-a', capacity_gbps: 100 }],
      servers: [
        {
          id: 'srv-1',
          uplink: '$.switches[0]',
          bandwidth_gbps: 40,
          req_id: 0,
        },
      ],
    },
  }).replace('"req_id":0', '"req_id":9007199254740993');

  return {
    validFabric,
    warnFabric,
    overbookedFabric,
    repairedFabric,
    reassignEvent,
    unauthorizedDeleteFabric,
    secretFabric,
    bigIntInputJson,
  };
}

export function buildCasesSpec(): {
  cases: McpCase[];
  sessions: McpSessionSpec[];
} {
  const fx = buildFabricFixtures();
  const st = makeFabricStates();

  const cases: McpCase[] = [
    {
      name: 'tool_catalog_locked_and_mutable',
      op: 'tool_definitions',
      policy: { rule_policy: 'locked', advertise_locked_policy_tools: true },
      formats: ['mcp', 'openai', 'anthropic'],
    },
    {
      name: 'tool_catalog_hidden_locked_policy',
      op: 'tool_definitions',
      policy: { rule_policy: 'locked', advertise_locked_policy_tools: false },
      formats: ['mcp'],
    },
    {
      name: 'alias_normalization',
      op: 'alias_normalization',
      raw_names: [
        'registry_list',
        'registry.list',
        'model_describe',
        'model.describe',
        'model_validate',
        'model.validate',
        'model.evaluate',
        'model.explain',
        'model.impact',
        'transition.describe',
        'transition.check',
        'transition.apply',
        'policy.register_model',
        'policy.register_transition',
        'audit.log',
        'model.unknown_tool',
      ],
    },
    {
      name: 'describe_and_validate_matrix',
      op: 'tool_calls',
      policy: { rule_policy: 'locked', data_policy: 'validate_and_evaluate' },
      preload_models: { fabric: 'tests/mcp/fabric.ir.json' },
      preload_transitions: { fabric_ops: 'tests/mcp/fabric_ops.transition.json' },
      calls: [
        { tool: 'registry_list' },
        {
          tool: 'model_describe',
          args: { model_id: 'fabric', include_ir: false, include_json_schema: true },
        },
        { tool: 'transition_describe', args: { transition_id: 'fabric_ops' } },
        {
          tool: 'model.validate',
          args: { model_id: 'fabric', inputs: { fabric: st.validFabric } },
        },
        {
          tool: 'model_validate',
          args: { model_id: 'fabric', inputs: { fabric: st.warnFabric }, fail_on_warn: false },
        },
        {
          tool: 'model_validate',
          args: { model_id: 'fabric', inputs: { fabric: st.warnFabric }, fail_on_warn: true },
        },
        {
          tool: 'model_validate',
          args: { model_id: 'fabric', inputs: { fabric: st.overbookedFabric } },
        },
      ],
    },
    {
      name: 'evaluate_bigint_and_secret_redaction',
      op: 'tool_calls',
      policy: {
        rule_policy: 'locked',
        secret_policy: {
          allow_dynamic_files: false,
          allowed_roots: ['tests/mcp'],
          redact_paths: ['report.servers[*].admin_token', '/etc/secrets'],
        },
      },
      preload_models: { fabric: 'tests/mcp/fabric.ir.json' },
      calls: [
        {
          tool: 'model_evaluate',
          args_json: JSON.stringify({
            model_id: 'fabric',
            input_json: {
              fabric: st.bigIntInputJson.slice('{"fabric":'.length, -1),
            },
          }),
          omit_host_int_fields: true,
        },
        {
          tool: 'model_evaluate',
          args: { model_id: 'fabric', inputs: { fabric: st.secretFabric } },
        },
        {
          tool: 'model_validate',
          args: { model_id: 'fabric', file: '/etc/passwd' },
        },
        {
          tool: 'model_validate',
          args: {
            model_id: 'fabric',
            inputs: {
              fabric: {
                switches: [{ id: 'sw-a', capacity_gbps: 100 }],
                servers: [
                  {
                    id: 'srv-1',
                    uplink: '$.switches[0]',
                    bandwidth_gbps: 40,
                    admin_token: '$env:SECRET_API_KEY',
                  },
                ],
              },
            },
          },
        },
      ],
    },
    {
      name: 'explain_impact_repair_and_commit_gate',
      op: 'tool_calls',
      policy: { rule_policy: 'locked' },
      preload_models: { fabric: 'tests/mcp/fabric.ir.json' },
      preload_transitions: { fabric_ops: 'tests/mcp/fabric_ops.transition.json' },
      calls: [
        {
          tool: 'model_explain',
          args: {
            model_id: 'fabric',
            inputs: { fabric: st.overbookedFabric },
            diagnostic_id: 'overbooked',
          },
        },
        {
          tool: 'model_impact',
          args: {
            model_id: 'fabric',
            symbol_ids: ['Server.bandwidth_gbps'],
            transitive: true,
          },
        },
        {
          tool: 'model_impact',
          args: {
            model_id: 'fabric',
            changed_paths: ['$.servers[2].uplink', '$.switches[0]'],
            inputs: { fabric: st.overbookedFabric },
            transitive: true,
          },
        },
        {
          tool: 'model_validate',
          args: { model_id: 'fabric', inputs: { fabric: st.repairedFabric } },
        },
        {
          tool: 'transition_check',
          args: {
            transition_id: 'fabric_ops',
            operation: 'check',
            before: st.validFabric,
            event: st.reassignEvent,
            after: st.repairedFabric,
          },
        },
        {
          tool: 'transition_check',
          args: {
            transition_id: 'fabric_ops',
            operation: 'check',
            before: st.validFabric,
            event: st.reassignEvent,
            after: st.unauthorizedDeleteFabric,
          },
        },
      ],
    },
    {
      name: 'transitions_apply_trace_invariants_and_merge',
      op: 'tool_calls',
      policy: { rule_policy: 'locked' },
      preload_transitions: { fabric_ops: 'tests/mcp/fabric_ops.transition.json' },
      calls: [
        {
          tool: 'transition_apply',
          args: {
            transition_id: 'fabric_ops',
            operation: 'apply',
            before: st.validFabric,
            event: { type: 'scale_switch', switch_id: 'sw-a', capacity_gbps: 200 },
          },
        },
        {
          tool: 'transition_apply',
          args: {
            transition_id: 'fabric_ops',
            operation: 'simulate_trace',
            before: st.validFabric,
            steps: [
              {
                transition: 'scale_switch',
                event: { type: 'scale_switch', switch_id: 'sw-a', capacity_gbps: 200 },
              },
              {
                transition: 'scale_switch',
                event: { type: 'scale_switch', switch_id: 'sw-b', capacity_gbps: 150 },
              },
            ],
          },
        },
        {
          tool: 'transition_check',
          args: {
            transition_id: 'fabric_ops',
            operation: 'invariants',
            before: st.validFabric,
            after: {
              switches: [
                { id: 'sw-a', capacity_gbps: 200 },
                { id: 'sw-b', capacity_gbps: 100 },
              ],
              servers: st.validFabric.servers,
            },
          },
        },
        {
          tool: 'transition_check',
          args: {
            transition_id: 'fabric_ops',
            operation: 'merge',
            base: st.validFabric,
            left: {
              switches: [
                { id: 'sw-a', capacity_gbps: 200 },
                { id: 'sw-b', capacity_gbps: 100 },
              ],
              servers: st.validFabric.servers,
            },
            right: {
              switches: [
                { id: 'sw-a', capacity_gbps: 100 },
                { id: 'sw-b', capacity_gbps: 300 },
              ],
              servers: st.validFabric.servers,
            },
            policy: 'disjoint_entity_merge',
          },
        },
      ],
    },
    {
      name: 'authority_gate_locked_and_inspect_only',
      op: 'tool_calls',
      policy: { rule_policy: 'locked', data_policy: 'inspect_only' },
      preload_models: { fabric: 'tests/mcp/fabric.ir.json' },
      preload_transitions: { fabric_ops: 'tests/mcp/fabric_ops.transition.json' },
      calls: [
        { tool: 'model_describe', args: { model_id: 'fabric' } },
        {
          tool: 'model_validate',
          args: { model_id: 'fabric', inputs: { fabric: st.validFabric } },
        },
        {
          tool: 'model_evaluate',
          args: { model_id: 'fabric', inputs: { fabric: st.validFabric } },
        },
        {
          tool: 'model_explain',
          args: { model_id: 'fabric', inputs: { fabric: st.overbookedFabric } },
        },
        {
          tool: 'policy_register_model',
          args: { model_id: 'fabric_new', model_ir_json: fx.fabricIrText },
        },
        {
          tool: 'policy_register_transition',
          args: { transition_id: 'fabric_ops_new', transition_ir_json: fx.fabricTransitionText },
        },
        { tool: 'audit_log', args: { from_seq: 0, limit: 20 } },
      ],
    },
    {
      name: 'authority_gate_pinned_weakened_hash_ext_and_strengthening',
      op: 'tool_calls',
      policy: {
        rule_policy: 'mutable',
        forbid_rule_weakening: true,
        extension_policy: { allow_non_portable: false, allowed_extensions: [] },
      },
      preload_models: { fabric: 'tests/mcp/fabric.ir.json' },
      calls: [
        // `fabric` was preloaded pinned -> AUTH_RULE_PINNED
        {
          tool: 'policy_register_model',
          args: { model_id: 'fabric', model_ir_json: fx.strengthenedIrText },
        },
        // Non-portable extension rejected -> AUTH_EXTENSION_DENIED
        {
          tool: 'policy_register_model',
          args: { model_id: 'ext_model', model_ir_json: fx.extensionIrText },
        },
        // Register new unpinned model under mutable policy -> allowed!
        {
          tool: 'policy_register_model',
          args: {
            model_id: 'fabric_mutable',
            model_ir_json: fx.fabricIrText,
            expected_sha256: fx.fabricSha256,
          },
        },
        // Attempt rule weakening (removed assert) -> AUTH_RULE_WEAKENED
        {
          tool: 'policy_register_model',
          args: { model_id: 'fabric_mutable', model_ir_json: fx.removedAssertIrText },
        },
        // Attempt wrong expected_sha256 -> AUTH_HASH_MISMATCH
        {
          tool: 'policy_register_model',
          args: {
            model_id: 'fabric_mutable',
            model_ir_json: fx.strengthenedIrText,
            expected_sha256: '0000000000000000000000000000000000000000000000000000000000000000',
          },
        },
        // Pure additive strengthening with exact expected_sha256 -> allowed!
        {
          tool: 'policy_register_model',
          args: {
            model_id: 'fabric_mutable',
            model_ir_json: fx.strengthenedIrText,
            expected_sha256: fx.strengthenedSha256,
          },
        },
        { tool: 'audit_log', args: { from_seq: 1, limit: 10 } },
      ],
    },
    {
      name: 'preload_hash_mismatch_error',
      op: 'register_error',
      kind: 'model',
      id: 'fabric',
      artifact_file: 'tests/mcp/fabric.ir.json',
      expected_sha256: 'ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
    },
    {
      name: 'preload_extension_denied_error',
      op: 'register_error',
      policy: { extension_policy: { allow_non_portable: false, allowed_extensions: [] } },
      kind: 'model',
      id: 'ext_fabric',
      artifact_json: fx.extensionIrText,
    },
    {
      name: 'rule_delta_strengthening',
      op: 'rule_delta',
      kind: 'model',
      prev_file: 'tests/mcp/fabric.ir.json',
      next_json: fx.strengthenedIrText,
    },
    {
      name: 'rule_delta_removed_assert',
      op: 'rule_delta',
      kind: 'model',
      prev_file: 'tests/mcp/fabric.ir.json',
      next_json: fx.removedAssertIrText,
    },
    {
      name: 'rule_delta_severity_downgrade',
      op: 'rule_delta',
      kind: 'model',
      prev_file: 'tests/mcp/fabric.ir.json',
      next_json: fx.downgradedWarnIrText,
    },
    {
      name: 'rule_delta_widened_range',
      op: 'rule_delta',
      kind: 'model',
      prev_file: 'tests/mcp/fabric.ir.json',
      next_json: fx.widenedRangeIrText,
    },
    {
      name: 'rule_delta_opened_record',
      op: 'rule_delta',
      kind: 'model',
      prev_file: 'tests/mcp/fabric.ir.json',
      next_json: fx.openedRecordIrText,
    },
    {
      name: 'rule_delta_added_extension',
      op: 'rule_delta',
      kind: 'model',
      prev_file: 'tests/mcp/fabric.ir.json',
      next_json: fx.extensionIrText,
    },
    {
      name: 'rule_delta_loosened_frame',
      op: 'rule_delta',
      kind: 'transition',
      prev_file: 'tests/mcp/fabric_ops.transition.json',
      next_json: fx.loosenedFrameTrText,
    },
    {
      name: 'rule_delta_removed_identity',
      op: 'rule_delta',
      kind: 'transition',
      prev_file: 'tests/mcp/fabric_ops.transition.json',
      next_json: fx.removedIdentityTrText,
    },
    {
      name: 'mcp_jsonrpc_protocol_session',
      op: 'mcp_protocol',
      policy: { rule_policy: 'locked' },
      preload_models: { fabric: 'tests/mcp/fabric.ir.json' },
      preload_transitions: { fabric_ops: 'tests/mcp/fabric_ops.transition.json' },
      request_lines: [
        JSON.stringify({
          jsonrpc: '2.0',
          id: 1,
          method: 'initialize',
          params: { protocolVersion: '2025-03-26', clientInfo: { name: 'corpus', version: '1.0' } },
        }),
        JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }),
        JSON.stringify({
          jsonrpc: '2.0',
          id: 2,
          method: 'initialize',
          params: { protocolVersion: '2024-11-05' },
        }),
        JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'ping' }),
        JSON.stringify({ jsonrpc: '2.0', id: 4, method: 'resources/list' }),
        JSON.stringify({
          jsonrpc: '2.0',
          id: 5,
          method: 'resources/read',
          params: { uri: 'decl://models/fabric/ir' },
        }),
        `{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"model.evaluate","arguments":{"model_id":"fabric","input_json":{"fabric":${JSON.stringify(st.bigIntInputJson.slice('{"fabric":'.length, -1))}}}}}`,
        '{not valid json',
        JSON.stringify({ jsonrpc: '2.0', id: 7, method: 'unknown/method' }),
      ],
    },
  ];

  // Scripted stdio CLI sessions under tests/mcp/sessions/
  const repairStdin = [
    JSON.stringify({
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: { protocolVersion: '2025-03-26' },
    }),
    JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 2,
      method: 'tools/call',
      params: {
        name: 'model_validate',
        arguments: { model_id: 'fabric', inputs: { fabric: st.overbookedFabric } },
      },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 3,
      method: 'tools/call',
      params: {
        name: 'model_explain',
        arguments: {
          model_id: 'fabric',
          inputs: { fabric: st.overbookedFabric },
          diagnostic_id: 'overbooked',
        },
      },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 4,
      method: 'tools/call',
      params: {
        name: 'model_impact',
        arguments: {
          model_id: 'fabric',
          changed_paths: ['$.servers[2].uplink'],
          inputs: { fabric: st.overbookedFabric },
        },
      },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 5,
      method: 'tools/call',
      params: {
        name: 'model_validate',
        arguments: { model_id: 'fabric', inputs: { fabric: st.repairedFabric } },
      },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 6,
      method: 'tools/call',
      params: {
        name: 'transition_check',
        arguments: {
          transition_id: 'fabric_ops',
          operation: 'check',
          before: st.validFabric,
          event: st.reassignEvent,
          after: st.repairedFabric,
        },
      },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 7,
      method: 'tools/call',
      params: { name: 'audit_log', arguments: { from_seq: 0, limit: 20 } },
    }),
  ];

  const authStdin = [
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
      params: {
        name: 'policy_register_model',
        arguments: { model_id: 'fabric', model_ir_json: fx.removedAssertIrText },
      },
    }),
    JSON.stringify({
      jsonrpc: '2.0',
      id: 3,
      method: 'tools/call',
      params: { name: 'audit_log', arguments: { from_seq: 0, limit: 10 } },
    }),
  ];

  const computeExpectedStdout = (policy: AuthorityPolicy, stdinLines: string[]): string[] => {
    const ws = new AgentWorkspace({ policy });
    ws.registerModel('fabric', fx.fabricIrText, {
      source: 'tests/mcp/fabric.ir.json',
      pinned: true,
    });
    ws.registerTransition('fabric_ops', fx.fabricTransitionText, {
      source: 'tests/mcp/fabric_ops.transition.json',
      pinned: true,
    });
    const srv = new McpServerCore(ws);
    const out: string[] = [];
    for (const line of stdinLines) {
      const resp = scrubMcpServerVersion(srv.handleLine(line));
      if (resp !== null) out.push(resp);
    }
    return out;
  };

  const sessions: McpSessionSpec[] = [
    {
      name: 'repair_loop',
      description:
        'End-to-end Generate -> Validate -> Explain -> Impact -> Repair -> Transition-Check stdio session',
      args: [
        'mcp',
        '--model',
        'fabric=tests/mcp/fabric.ir.json',
        '--transition',
        'fabric_ops=tests/mcp/fabric_ops.transition.json',
        '--pin',
        `fabric=${fx.fabricSha256}`,
        '--pin',
        `fabric_ops=${fx.fabricTransitionSha256}`,
      ],
      stdin_lines: repairStdin,
      expected_exit: 0,
      expected_stdout_lines: computeExpectedStdout({ rule_policy: 'locked' }, repairStdin),
    },
    {
      name: 'authority_gate',
      description:
        'Locked authority policy rejects rule tampering over stdio and records AUTH_RULE_LOCKED in audit trail',
      args: [
        'mcp',
        '--model',
        'fabric=tests/mcp/fabric.ir.json',
        '--transition',
        'fabric_ops=tests/mcp/fabric_ops.transition.json',
        '--rule-policy',
        'locked',
      ],
      stdin_lines: authStdin,
      expected_exit: 0,
      expected_stdout_lines: computeExpectedStdout({ rule_policy: 'locked' }, authStdin),
    },
  ];

  return { cases, sessions };
}

function buildWorkspaceForCase(c: McpCase): AgentWorkspace {
  const ws = new AgentWorkspace({ policy: c.policy });
  if (c.preload_models) {
    for (const id of Object.keys(c.preload_models).sort()) {
      const rel = c.preload_models[id];
      ws.registerModel(id, readFileSync(rel, 'utf8'), { source: rel, pinned: true });
    }
  }
  if (c.preload_transitions) {
    for (const id of Object.keys(c.preload_transitions).sort()) {
      const rel = c.preload_transitions[id];
      ws.registerTransition(id, readFileSync(rel, 'utf8'), { source: rel, pinned: true });
    }
  }
  return ws;
}

export function runCase(c: McpCase): Answer {
  switch (c.op) {
    case 'tool_definitions': {
      const ws = buildWorkspaceForCase(c);
      const defsByFormat: Record<string, unknown> = {};
      for (const fmt of c.formats ?? ['mcp']) {
        defsByFormat[fmt] = ws.toToolDefinitions(fmt);
      }
      return normalizeValue({
        name: c.name,
        formats: defsByFormat,
      }) as Answer;
    }

    case 'alias_normalization': {
      const mapped = (c.raw_names ?? []).map((raw) => ({
        raw,
        canonical: normalizeToolName(raw),
      }));
      return { name: c.name, mappings: mapped };
    }

    case 'tool_calls': {
      const ws = buildWorkspaceForCase(c);
      const results: Answer[] = [];
      for (const spec of c.calls ?? []) {
        const res =
          spec.args_json !== undefined
            ? ws.callToolCore(spec.tool, jsonToCoreValue(spec.args_json))
            : ws.callTool(spec.tool, spec.args ?? {});
        const entry: Answer = {
          tool: res.tool,
          is_error: res.is_error,
          content_json: res.content_json,
        };
        if (!spec.omit_host_int_fields) {
          entry.structured = res.structured;
        } else {
          // Cross-language lossless projection: keep scalar flags & JSON strings only
          const s = res.structured;
          entry.structured_lossless = {
            ok: s.ok,
            model_id: s.model_id,
            kind: s.kind,
            contract_sha256: s.contract_sha256,
            portable: s.portable,
            int_precision_loss: s.int_precision_loss,
            outputs_json: s.outputs_json,
            diagnostics: s.diagnostics,
          };
        }
        results.push(entry);
      }
      assert.equal(ws.verifyAuditChain(), true, `${c.name}: audit chain verification failed`);
      return normalizeValue({
        name: c.name,
        audit_chain_valid: verifyAuditChain(ws.auditRecords()),
        results,
      }) as Answer;
    }

    case 'register_error': {
      const ws = new AgentWorkspace({ policy: c.policy });
      let errorMessage = '';
      try {
        if (c.kind === 'model') {
          const text = c.artifact_file
            ? readFileSync(c.artifact_file, 'utf8')
            : (c.artifact_json ?? '');
          ws.registerModel(c.id ?? 'artifact', text, {
            source: c.artifact_file ?? '<inline>',
            ...(c.expected_sha256 ? { expectedSha256: c.expected_sha256 } : {}),
          });
        } else if (c.kind === 'schema') {
          ws.registerSchema(c.id ?? 'schema', c.schema_obj ?? {}, {
            ...(c.expected_sha256 ? { expectedSha256: c.expected_sha256 } : {}),
          });
        } else {
          const text = c.artifact_file
            ? readFileSync(c.artifact_file, 'utf8')
            : (c.artifact_json ?? '');
          ws.registerTransition(c.id ?? 'transition', text, {
            source: c.artifact_file ?? '<inline>',
            ...(c.expected_sha256 ? { expectedSha256: c.expected_sha256 } : {}),
          });
        }
      } catch (err: unknown) {
        errorMessage = err instanceof Error ? err.message : String(err);
      }
      assert.ok(errorMessage.length > 0, `${c.name}: expected registration error`);
      return {
        name: c.name,
        rejected: true,
        error: errorMessage,
      };
    }

    case 'rule_delta': {
      if (c.kind === 'model') {
        const prevText = c.prev_file ? readFileSync(c.prev_file, 'utf8') : (c.prev_json ?? '');
        const nextText = c.next_file ? readFileSync(c.next_file, 'utf8') : (c.next_json ?? '');
        const pPrev = parseIr(prevText, '<prev>');
        const pNext = parseIr(nextText, '<next>');
        assert.equal(pPrev.ok && !!pPrev.envelope, true);
        assert.equal(pNext.ok && !!pNext.envelope, true);
        const delta = computeRuleDelta(pPrev.envelope!, pNext.envelope!);
        return normalizeValue({ name: c.name, kind: 'model', delta }) as Answer;
      }
      const prevText = c.prev_file ? readFileSync(c.prev_file, 'utf8') : (c.prev_json ?? '');
      const nextText = c.next_file ? readFileSync(c.next_file, 'utf8') : (c.next_json ?? '');
      const pPrev = parseTransitionIr(prevText, { allowExtensions: ['*'] });
      const pNext = parseTransitionIr(nextText, { allowExtensions: ['*'] });
      assert.equal(pPrev.ok && !!pPrev.envelope, true);
      assert.equal(pNext.ok && !!pNext.envelope, true);
      const delta = computeRuleDelta(pPrev.envelope!, pNext.envelope!);
      return normalizeValue({ name: c.name, kind: 'transition', delta }) as Answer;
    }

    case 'mcp_protocol': {
      const ws = buildWorkspaceForCase(c);
      const server = new McpServerCore(ws);
      const response_lines = (c.request_lines ?? []).map((line) =>
        scrubMcpServerVersion(server.handleLine(line)),
      );
      return {
        name: c.name,
        audit_chain_valid: verifyAuditChain(ws.auditRecords()),
        response_lines,
      };
    }
  }
}

export function runAll(): { cases: McpCase[]; answers: Answer[] } {
  process.chdir(root);
  const cases: McpCase[] = JSON.parse(readFileSync('tests/mcp/cases.json', 'utf8')) as McpCase[];
  const answers = cases.map((c) => runCase(c));
  return { cases, answers };
}

function writeCorpusFiles(): void {
  process.chdir(root);
  mkdirSync(resolve(root, 'tests/mcp/sessions'), { recursive: true });
  const fx = buildFabricFixtures();
  writeFileSync(
    resolve(root, 'tests/mcp/fabric.ir.json'),
    `${JSON.stringify(fx.fabricIr, null, 2)}\n`,
  );
  writeFileSync(
    resolve(root, 'tests/mcp/fabric_ops.transition.json'),
    `${JSON.stringify(fx.fabricTransition, null, 2)}\n`,
  );

  const { cases, sessions } = buildCasesSpec();
  writeFileSync(resolve(root, 'tests/mcp/cases.json'), `${JSON.stringify(cases, null, 2)}\n`);
  for (const s of sessions) {
    writeFileSync(
      resolve(root, `tests/mcp/sessions/${s.name}.json`),
      `${JSON.stringify(s, null, 2)}\n`,
    );
  }
  const { answers } = runAll();
  writeFileSync(resolve(root, 'tests/mcp/expected.json'), `${JSON.stringify(answers, null, 2)}\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  if (process.argv.includes('--write')) {
    writeCorpusFiles();
    console.log(
      'wrote tests/mcp/{fabric.ir.json,fabric_ops.transition.json,cases.json,expected.json,sessions/*.json}',
    );
  } else {
    const out = `${JSON.stringify(runAll().answers, null, 2)}\n`;
    process.stdout.write(out);
  }
}
