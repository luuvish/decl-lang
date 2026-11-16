/**
 * Stage 4: Parser-free AI Agent Workspace, Authority & Rule-Weakening Gate,
 * Tamper-Evident Hash-Chained Audit Trail, LLM Tool Projections, and
 * Transport-Neutral JSON-RPC 2.0 `McpServerCore` (`docs/design/09_stage4_mcp_agent_tools.md`).
 *
 * Imports zero parser (`./parse.ts`), WASM, or Node built-in modules (`node:*`)
 * so `decl-lang/core` stays 100% browser- and edge-worker-portable.
 */
import {
  compileModel,
  CompiledModel,
  coreValueToJson,
  cv,
  jsonToCoreValue,
  normalizeTracePath,
  type CoreDiagnostic,
  type CoreInput,
  type CoreValue,
  type ModelSummary,
  type RuntimeDependencyTrace,
  type RuntimeRefEdge,
  type StaticDependencyGraph,
} from './core-model.ts';
import { sha256Hex } from './host.ts';
import {
  parseIr,
  serializeIr,
  validateIrEnvelope,
  type IrBound,
  type IrDecl,
  type IrElseTail,
  type IrEnvelope,
  type IrExpr,
  type IrMember,
  type IrScalar,
  type IrSeverity,
  type IrTemplatePart,
  type IrType,
} from './ir.ts';
import { fromJsonSchema, toJsonSchema, type LossPolicy } from './json-schema.ts';
import { CompiledSchema } from './schema.ts';
import { parsePath, pathStr, type Seg } from './semantics.ts';
import { subsumes } from './subsume.ts';
import {
  compileTransition,
  CompiledTransition,
  parseTransitionIr,
  serializeTransitionIr,
  type IrEntityIdentity,
  type IrEntityInvariant,
  type IrFramePolicy,
  type IrTransitionDef,
  type MergePolicy,
  type StateDiff,
  type TraceStepInput,
  type TransitionInspection,
  type TransitionIrEnvelope,
  type TransitionIssue,
} from './transition.ts';
import { VERSION } from './version.ts';

export const MCP_PROTOCOL_VERSION = '2025-03-26';
export const MCP_LEGACY_PROTOCOL_VERSION = '2024-11-05';

// ---------------- authority, policy, and error types ----------------

export type AuthErrorCode =
  | 'AUTH_RULE_LOCKED'
  | 'AUTH_RULE_PINNED'
  | 'AUTH_RULE_WEAKENED'
  | 'AUTH_HASH_MISMATCH'
  | 'AUTH_DATA_DENIED'
  | 'AUTH_EXTENSION_DENIED'
  | 'AUTH_SECRET_PATH_DENIED';

export type ToolErrorCode =
  AuthErrorCode | 'TOOL_NOT_FOUND' | 'ARTIFACT_NOT_FOUND' | 'INVALID_ARGUMENTS' | 'COMPILE_ERROR';

export type RulePolicy = 'locked' | 'append_only' | 'mutable';
export type DataPolicy = 'validate_and_evaluate' | 'inspect_only';

export type ExtensionPolicy = {
  allow_non_portable?: boolean;
  allowed_extensions?: string[];
};

export type SecretPolicy = {
  allow_dynamic_files?: boolean;
  allowed_roots?: string[];
  redact_paths?: string[];
};

export type AuthorityPolicy = {
  rule_policy?: RulePolicy;
  forbid_rule_weakening?: boolean;
  advertise_locked_policy_tools?: boolean;
  data_policy?: DataPolicy;
  extension_policy?: ExtensionPolicy;
  secret_policy?: SecretPolicy;
};

export type ResolvedAuthorityPolicy = {
  rule_policy: RulePolicy;
  forbid_rule_weakening: boolean;
  advertise_locked_policy_tools: boolean;
  data_policy: DataPolicy;
  extension_policy: {
    allow_non_portable: boolean;
    allowed_extensions: string[];
  };
  secret_policy: {
    allow_dynamic_files: boolean;
    allowed_roots: string[];
    redact_paths: string[];
  };
};

export type SeverityDowngrade = {
  id: string;
  from: IrSeverity;
  to: IrSeverity;
};

export type RuleDelta = {
  rule_weakened: boolean;
  reasons: string[];
  added_constraints: string[];
  removed_constraints: string[];
  downgraded_severities: SeverityDowngrade[];
  loosened_frames: string[];
  removed_identities: string[];
  added_extensions: string[];
};

export type AuditRecord = {
  seq: number;
  action: 'init_register' | 'tool_call';
  tool: string;
  target_id?: string;
  status: 'allowed' | 'denied' | 'error';
  auth_code?: AuthErrorCode;
  prev_artifact_sha256?: string;
  artifact_sha256?: string;
  args_sha256: string;
  result_ok: boolean;
  rule_delta?: RuleDelta;
  prev_entry_hash: string;
  entry_hash: string;
};

export type ToolSchemaFormat = 'mcp' | 'openai' | 'anthropic';

export type McpToolAnnotations = {
  readOnlyHint: boolean;
  destructiveHint: boolean;
  idempotentHint: boolean;
  openWorldHint: boolean;
};

export type McpToolDefinition = {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  annotations: McpToolAnnotations;
};

export type OpenAiToolDefinition = {
  type: 'function';
  function: {
    name: string;
    description: string;
    parameters: Record<string, unknown>;
  };
};

export type AnthropicToolDefinition = {
  name: string;
  description: string;
  input_schema: Record<string, unknown>;
};

export type AgentDiagnostic = {
  file: string;
  code?: string;
  id?: string;
  severity: IrSeverity;
  message: string;
  path: string;
  location?: { file: string; line: number; col: number };
  rule_node_id?: string;
};

export type AgentToolResult = {
  is_error: boolean;
  tool: string;
  content_core: CoreValue;
  content_json: string;
  structured: Record<string, unknown>;
};

export type RegisterArtifactOptions = {
  pinned?: boolean;
  expectedSha256?: string;
  source?: string;
};

// ---------------- small pure helpers ----------------

const ZERO_HASH = '0'.repeat(64);
const SAFE_INT_MIN = BigInt(Number.MIN_SAFE_INTEGER);
const SAFE_INT_MAX = BigInt(Number.MAX_SAFE_INTEGER);

function cmpLex(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function dedupeSorted(items: readonly string[]): string[] {
  return [...new Set(items)].sort(cmpLex);
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function isCoreValueShape(v: unknown): v is CoreValue {
  if (!isPlainObject(v) || typeof v.k !== 'string') return false;
  switch (v.k) {
    case 'null':
      return true;
    case 'bool':
      return typeof v.v === 'boolean';
    case 'int':
      return typeof v.v === 'bigint';
    case 'float':
      return typeof v.v === 'number';
    case 'string':
      return typeof v.v === 'string';
    case 'array':
      return Array.isArray(v.items);
    case 'object':
      return Array.isArray(v.entries);
    default:
      return false;
  }
}

/** Convert an untagged JS argument value or lossless `CoreValue` into a normalized `CoreValue`. */
export function jsArgToCoreValue(v: unknown): CoreValue {
  if (isCoreValueShape(v)) return v;
  if (v === null || v === undefined) return cv.null();
  if (typeof v === 'boolean') return cv.bool(v);
  if (typeof v === 'bigint') return cv.int(v);
  if (typeof v === 'number') {
    if (!Number.isFinite(v)) throw new Error('non-finite JSON number');
    const clean = Object.is(v, -0) ? 0 : v;
    if (Number.isInteger(clean) && Number.isSafeInteger(clean)) {
      return cv.int(BigInt(clean));
    }
    return cv.float(clean);
  }
  if (typeof v === 'string') return cv.str(v);
  if (Array.isArray(v)) return cv.arr(v.map(jsArgToCoreValue));
  if (isPlainObject(v)) {
    const entries: [string, CoreValue][] = [];
    for (const [k, val] of Object.entries(v)) {
      if (val !== undefined) entries.push([k, jsArgToCoreValue(val)]);
    }
    return cv.obj(entries);
  }
  throw new Error(`unsupported argument value type: ${typeof v}`);
}

function coreValueToHostJson(v: CoreValue): { value: unknown; intPrecisionLoss: boolean } {
  switch (v.k) {
    case 'null':
      return { value: null, intPrecisionLoss: false };
    case 'bool':
      return { value: v.v, intPrecisionLoss: false };
    case 'int': {
      const loss = v.v < SAFE_INT_MIN || v.v > SAFE_INT_MAX;
      return { value: Number(v.v), intPrecisionLoss: loss };
    }
    case 'float':
      return { value: Object.is(v.v, -0) ? 0 : v.v, intPrecisionLoss: false };
    case 'string':
      return { value: v.v, intPrecisionLoss: false };
    case 'array': {
      let loss = false;
      const items = v.items.map((item) => {
        const sub = coreValueToHostJson(item);
        if (sub.intPrecisionLoss) loss = true;
        return sub.value;
      });
      return { value: items, intPrecisionLoss: loss };
    }
    case 'object': {
      let loss = false;
      const out: Record<string, unknown> = {};
      for (const [k, val] of v.entries) {
        const sub = coreValueToHostJson(val);
        if (sub.intPrecisionLoss) loss = true;
        out[k] = sub.value;
      }
      return { value: out, intPrecisionLoss: loss };
    }
  }
}

function canonicalSortCoreValue(v: CoreValue): CoreValue {
  switch (v.k) {
    case 'array':
      return cv.arr(v.items.map(canonicalSortCoreValue));
    case 'object': {
      const sorted = [...v.entries].sort(([a], [b]) => cmpLex(a, b));
      return cv.obj(sorted.map(([k, val]) => [k, canonicalSortCoreValue(val)]));
    }
    default:
      return v;
  }
}

function coreObjGet(obj: CoreValue, key: string): CoreValue | undefined {
  if (obj.k !== 'object') return undefined;
  const hit = obj.entries.find(([k]) => k === key);
  return hit ? hit[1] : undefined;
}

function coreObjToMap(obj: CoreValue): Map<string, CoreValue> {
  const out = new Map<string, CoreValue>();
  if (obj.k !== 'object') return out;
  for (const [k, v] of obj.entries) out.set(k, v);
  return out;
}

// ---------------- canonical fragment encoders for rule delta analysis ----------------

function encScalarFrag(s: IrScalar): string {
  switch (s.k) {
    case 'null':
      return '{"k":"null"}';
    case 'bool':
      return `{"k":"bool","v":${s.v ? 'true' : 'false'}}`;
    case 'int':
    case 'float':
    case 'string':
      return `{"k":${JSON.stringify(s.k)},"v":${JSON.stringify(s.v)}}`;
  }
}

function encBoundFrag(b: IrBound): string {
  return b.k === 'const'
    ? `{"k":"const","name":${JSON.stringify(b.name)}}`
    : `{"k":${JSON.stringify(b.k)},"v":${JSON.stringify(b.v)}}`;
}

function encTemplateFrag(parts: IrTemplatePart[]): string {
  return `[${parts
    .map((p) =>
      p.k === 'text'
        ? `{"k":"text","v":${JSON.stringify(p.v)}}`
        : `{"k":"expr","expr":${encExprFrag(p.expr)}}`,
    )
    .join(',')}]`;
}

function encTailFrag(t: IrElseTail): string {
  return t.t === 'inline'
    ? `{"t":"inline","severity":${JSON.stringify(t.severity)},"template":${encTemplateFrag(t.template)}}`
    : `{"t":"ref","name":${JSON.stringify(t.name)},"args":[${t.args.map(encExprFrag).join(',')}]}`;
}

function encExprFrag(x: IrExpr): string {
  switch (x.e) {
    case 'lit':
      return `{"e":"lit","value":${encScalarFrag(x.value)}}`;
    case 'quantity':
      return `{"e":"quantity","num":${JSON.stringify(x.num)},"unit":${JSON.stringify(x.unit)}}`;
    case 'template':
      return `{"e":"template","parts":${encTemplateFrag(x.parts)}}`;
    case 'name':
      return `{"e":"name","name":${JSON.stringify(x.name)}}`;
    case 'ctx':
      return `{"e":"ctx","name":${JSON.stringify(x.name)}}`;
    case 'referrers':
      return `{"e":"referrers","type":${JSON.stringify(x.type)},"member":${JSON.stringify(x.member)}}`;
    case 'obj':
      return `{"e":"obj","entries":[${x.entries
        .map((en) =>
          en.kind === 'spread'
            ? `{"kind":"spread","expr":${encExprFrag(en.expr)}}`
            : `{"kind":"kv","key":${JSON.stringify(en.key)},"val":${encExprFrag(en.val)}}`,
        )
        .join(',')}]}`;
    case 'arr':
      return `{"e":"arr","items":[${x.items
        .map((it) => `{"spread":${it.spread ? 'true' : 'false'},"expr":${encExprFrag(it.expr)}}`)
        .join(',')}]}`;
    case 'comp':
      return `{"e":"comp","head":${encExprFrag(x.head)},"clauses":[${x.clauses
        .map(
          (c) =>
            `{"v":${JSON.stringify(c.v)},"iter":${encExprFrag(c.iter)},"filters":[${c.filters.map(encExprFrag).join(',')}]}`,
        )
        .join(',')}]}`;
    case 'mapcomp':
      return `{"e":"mapcomp","key":${encExprFrag(x.key)},"val":${encExprFrag(x.val)},"clauses":[${x.clauses
        .map(
          (c) =>
            `{"v":${JSON.stringify(c.v)},"iter":${encExprFrag(c.iter)},"filters":[${c.filters.map(encExprFrag).join(',')}]}`,
        )
        .join(',')}]}`;
    case 'bin':
      return `{"e":"bin","op":${JSON.stringify(x.op)},"l":${encExprFrag(x.l)},"r":${encExprFrag(x.r)}}`;
    case 'un':
      return `{"e":"un","op":${JSON.stringify(x.op)},"x":${encExprFrag(x.x)}}`;
    case 'if':
      return `{"e":"if","c":${encExprFrag(x.c)},"t":${encExprFrag(x.t)},"f":${encExprFrag(x.f)}}`;
    case 'lambda':
      return `{"e":"lambda","params":[${x.params.map((p) => JSON.stringify(p)).join(',')}],"body":${encExprFrag(x.body)}}`;
    case 'call':
      return `{"e":"call","fn":${encExprFrag(x.fn)},"args":[${x.args.map(encExprFrag).join(',')}]}`;
    case 'member':
      return `{"e":"member","x":${encExprFrag(x.x)},"name":${JSON.stringify(x.name)}${x.safe ? ',"safe":true' : ''}}`;
    case 'index':
      return `{"e":"index","x":${encExprFrag(x.x)},"i":${encExprFrag(x.i)}}`;
    case 'with':
      return `{"e":"with","base":${encExprFrag(x.base)},"patch":${encExprFrag(x.patch)}}`;
    case 'pattern':
      return `{"e":"pattern","re":${JSON.stringify(x.re)}}`;
    case 'match':
      return `{"e":"match","subject":${encExprFrag(x.subject)},"arms":[${x.arms
        .map(
          (a) =>
            `{"v":${JSON.stringify(a.v)}${a.type ? `,"type":${encTypeFrag(a.type)}` : ''},"body":${encExprFrag(a.body)}}`,
        )
        .join(',')}]}`;
  }
}

function encMemberFrag(mem: IrMember): string {
  switch (mem.m) {
    case 'required':
    case 'optional':
      return `{"m":${JSON.stringify(mem.m)},"name":${JSON.stringify(mem.name)},"type":${encTypeFrag(mem.type)}}`;
    case 'defaulted':
      return `{"m":"defaulted","name":${JSON.stringify(mem.name)},"type":${encTypeFrag(mem.type)},"expr":${encExprFrag(mem.expr)}}`;
    case 'derived':
    case 'hidden':
      return `{"m":${JSON.stringify(mem.m)},"name":${JSON.stringify(mem.name)}${mem.type ? `,"type":${encTypeFrag(mem.type)}` : ''},"expr":${encExprFrag(mem.expr)}}`;
    case 'context':
      return `{"m":"context","variable":${JSON.stringify(mem.variable)},"type":${encTypeFrag(mem.type)}}`;
    case 'assert':
      return `{"m":"assert","name":${JSON.stringify(mem.name)},"cond":${encExprFrag(mem.cond)}${mem.tail ? `,"tail":${encTailFrag(mem.tail)}` : ''}}`;
    case 'when':
      return `{"m":"when","cond":${encExprFrag(mem.cond)},"body":[${mem.body.map(encMemberFrag).join(',')}]}`;
  }
}

function encTypeFrag(t: IrType): string {
  switch (t.k) {
    case 'prim':
      return `{"k":"prim","name":${JSON.stringify(t.name)}}`;
    case 'lit':
      return `{"k":"lit","value":${encScalarFrag(t.value)}}`;
    case 'range':
      return `{"k":"range","lo":${encBoundFrag(t.lo)},"hi":${encBoundFrag(t.hi)},"excl":${t.excl ? 'true' : 'false'}}`;
    case 'pattern':
      return `{"k":"pattern","re":${JSON.stringify(t.re)}}`;
    case 'record':
      return `{"k":"record","members":[${t.members.map(encMemberFrag).join(',')}],"open":${t.open ? 'true' : 'false'}}`;
    case 'map':
      return `{"k":"map","key":${encTypeFrag(t.key)},"val":${encTypeFrag(t.val)}}`;
    case 'array':
      return `{"k":"array","elem":${encTypeFrag(t.elem)}${t.lo ? `,"lo":${encBoundFrag(t.lo)}` : ''}${t.hi ? `,"hi":${encBoundFrag(t.hi)}` : ''}${t.excl ? ',"excl":true' : ''}}`;
    case 'union':
    case 'isect':
      return `{"k":${JSON.stringify(t.k)},"arms":[${t.arms.map(encTypeFrag).join(',')}]}`;
    case 'func':
      return `{"k":"func","params":[${t.params.map(encTypeFrag).join(',')}],"ret":${encTypeFrag(t.ret)}}`;
    case 'named':
      return `{"k":"named","name":${JSON.stringify(t.name)},"args":[${t.args.map(encTypeFrag).join(',')}]${t.preds?.length ? `,"preds":[${t.preds.map(encExprFrag).join(',')}]` : ''}${t.ext ? `,"ext":${encTypeFrag(t.ext)}` : ''}}`;
  }
}

function sevRank(s: IrSeverity): number {
  return s === 'error' ? 3 : s === 'warn' ? 2 : 1;
}

function exprContainsConjunct(haystack: IrExpr, needleCanon: string): boolean {
  if (encExprFrag(haystack) === needleCanon) return true;
  if (haystack.e === 'bin' && haystack.op === '&&') {
    return (
      exprContainsConjunct(haystack.l, needleCanon) || exprContainsConjunct(haystack.r, needleCanon)
    );
  }
  return false;
}

function resolveTailSeverity(
  tail: IrElseTail | undefined,
  diagSev: Map<string, IrSeverity>,
): IrSeverity {
  if (!tail) return 'error';
  if (tail.t === 'inline') return tail.severity;
  return diagSev.get(tail.name) ?? 'error';
}

type ExtractedConstraint = {
  id: string;
  cond: IrExpr;
  condJson: string;
  severity: IrSeverity;
};

type ExtractedModelFacts = {
  diagnostics: Map<string, IrSeverity>;
  constraints: Map<string, ExtractedConstraint>;
  closedRecords: Set<string>;
  openRecords: Set<string>;
};

function extractFactsFromMembers(
  members: IrMember[],
  scopePath: string,
  diagSev: Map<string, IrSeverity>,
  out: ExtractedModelFacts,
): void {
  for (const mem of members) {
    if (
      mem.m === 'required' ||
      mem.m === 'optional' ||
      mem.m === 'defaulted' ||
      mem.m === 'derived' ||
      mem.m === 'hidden'
    ) {
      if (mem.type) extractFactsFromType(mem.type, `${scopePath}.${mem.name}`, diagSev, out);
    } else if (mem.m === 'assert') {
      const id = `${scopePath}#assert:${mem.name}`;
      out.constraints.set(id, {
        id,
        cond: mem.cond,
        condJson: encExprFrag(mem.cond),
        severity: resolveTailSeverity(mem.tail, diagSev),
      });
    } else if (mem.m === 'when') {
      const condCanon = encExprFrag(mem.cond);
      const whenId = `${scopePath}#when:${condCanon}`;
      out.constraints.set(whenId, {
        id: whenId,
        cond: mem.cond,
        condJson: condCanon,
        severity: 'error',
      });
      extractFactsFromMembers(mem.body, `${scopePath}@when(${condCanon})`, diagSev, out);
    }
  }
}

function extractFactsFromType(
  ty: IrType,
  scopePath: string,
  diagSev: Map<string, IrSeverity>,
  out: ExtractedModelFacts,
): void {
  switch (ty.k) {
    case 'record':
      if (ty.open) out.openRecords.add(scopePath);
      else out.closedRecords.add(scopePath);
      extractFactsFromMembers(ty.members, scopePath, diagSev, out);
      break;
    case 'array':
      extractFactsFromType(ty.elem, `${scopePath}[]`, diagSev, out);
      break;
    case 'map':
      extractFactsFromType(ty.key, `${scopePath}<key>`, diagSev, out);
      extractFactsFromType(ty.val, `${scopePath}<val>`, diagSev, out);
      break;
    case 'union':
    case 'isect':
      ty.arms.forEach((arm, i) =>
        extractFactsFromType(arm, `${scopePath}[${ty.k}:${i}]`, diagSev, out),
      );
      break;
    case 'func':
      ty.params.forEach((p, i) => extractFactsFromType(p, `${scopePath}(arg${i})`, diagSev, out));
      extractFactsFromType(ty.ret, `${scopePath}(ret)`, diagSev, out);
      break;
    case 'named':
      ty.args.forEach((a, i) => extractFactsFromType(a, `${scopePath}<arg${i}>`, diagSev, out));
      for (const p of ty.preds ?? []) {
        const pCanon = encExprFrag(p);
        const pId = `${scopePath}#pred:${pCanon}`;
        out.constraints.set(pId, {
          id: pId,
          cond: p,
          condJson: pCanon,
          severity: 'error',
        });
      }
      if (ty.ext) extractFactsFromType(ty.ext, scopePath, diagSev, out);
      break;
  }
}

function collectModelFacts(env: IrEnvelope): ExtractedModelFacts {
  const diagSev = new Map<string, IrSeverity>();
  for (const mod of env.modules) {
    for (const decl of mod.declarations) {
      if (decl.d === 'diagnostic') {
        diagSev.set(`${mod.id}:${decl.name}`, decl.severity);
        if (!diagSev.has(decl.name)) diagSev.set(decl.name, decl.severity);
      }
    }
  }
  const out: ExtractedModelFacts = {
    diagnostics: diagSev,
    constraints: new Map(),
    closedRecords: new Set(),
    openRecords: new Set(),
  };
  for (const mod of env.modules) {
    for (const decl of mod.declarations) {
      if (decl.d === 'type') {
        extractFactsFromType(decl.type, `${mod.id}:type:${decl.name}`, diagSev, out);
        if (decl.tail) {
          const id = `${mod.id}:type:${decl.name}#tail`;
          const sev = resolveTailSeverity(decl.tail, diagSev);
          out.constraints.set(id, {
            id,
            cond: { e: 'lit', value: { k: 'bool', v: true } },
            condJson: '{"e":"lit","value":{"k":"bool","v":true}}',
            severity: sev,
          });
        }
      } else if (decl.d === 'input') {
        extractFactsFromType(decl.type, `${mod.id}:input:${decl.name}`, diagSev, out);
      } else if (decl.d === 'output') {
        extractFactsFromType(decl.type, `${mod.id}:output:${decl.name}`, diagSev, out);
      }
    }
  }
  return out;
}

function compareConstraintMaps(
  prevMap: Map<string, ExtractedConstraint>,
  nextMap: Map<string, ExtractedConstraint>,
  delta: RuleDelta,
): void {
  const keys = dedupeSorted([...prevMap.keys(), ...nextMap.keys()]);
  for (const id of keys) {
    const prev = prevMap.get(id);
    const next = nextMap.get(id);
    if (prev && !next) {
      delta.removed_constraints.push(id);
      continue;
    }
    if (!prev && next) {
      delta.added_constraints.push(id);
      continue;
    }
    if (prev && next) {
      if (sevRank(next.severity) < sevRank(prev.severity)) {
        delta.downgraded_severities.push({ id, from: prev.severity, to: next.severity });
      }
      if (prev.condJson !== next.condJson) {
        if (exprContainsConjunct(next.cond, prev.condJson)) {
          delta.added_constraints.push(`${id}[conjunct]`);
        } else {
          delta.removed_constraints.push(`${id}[modified]`);
        }
      }
    }
  }
}

function finalizeRuleDelta(delta: RuleDelta): RuleDelta {
  const reasons = dedupeSorted(delta.reasons);
  const added_constraints = dedupeSorted(delta.added_constraints);
  const removed_constraints = dedupeSorted(delta.removed_constraints);
  const dowSeen = new Set<string>();
  const downgraded_severities = delta.downgraded_severities
    .filter((d) => {
      const k = `${d.id}\0${d.from}\0${d.to}`;
      if (dowSeen.has(k)) return false;
      dowSeen.add(k);
      return true;
    })
    .sort((a, b) => cmpLex(a.id, b.id));
  const loosened_frames = dedupeSorted(delta.loosened_frames);
  const removed_identities = dedupeSorted(delta.removed_identities);
  const added_extensions = dedupeSorted(delta.added_extensions);
  const rule_weakened =
    reasons.length > 0 ||
    removed_constraints.length > 0 ||
    downgraded_severities.length > 0 ||
    loosened_frames.length > 0 ||
    removed_identities.length > 0 ||
    added_extensions.length > 0;
  return {
    rule_weakened,
    reasons,
    added_constraints,
    removed_constraints,
    downgraded_severities,
    loosened_frames,
    removed_identities,
    added_extensions,
  };
}

/** Compare two `decl-ir/v1` envelopes and detect any structural or semantic rule weakening (§2.2). */
export function computeModelRuleDelta(prev: IrEnvelope, next: IrEnvelope): RuleDelta {
  const delta: RuleDelta = {
    rule_weakened: false,
    reasons: [],
    added_constraints: [],
    removed_constraints: [],
    downgraded_severities: [],
    loosened_frames: [],
    removed_identities: [],
    added_extensions: [],
  };

  const prevExt = new Set(prev.extensions);
  for (const ext of next.extensions) {
    if (!prevExt.has(ext)) {
      delta.added_extensions.push(ext);
    }
  }
  if (delta.added_extensions.length > 0) {
    delta.reasons.push(
      `added non-portable extensions: ${dedupeSorted(delta.added_extensions).join(', ')}`,
    );
  }

  const prevFacts = collectModelFacts(prev);
  const nextFacts = collectModelFacts(next);

  for (const mod of prev.modules) {
    for (const decl of mod.declarations) {
      if (decl.d !== 'diagnostic') continue;
      const key = `${mod.id}:${decl.name}`;
      const nextDiag = next.modules
        .find((m) => m.id === mod.id)
        ?.declarations.find((d) => d.d === 'diagnostic' && d.name === decl.name);
      if (nextDiag && nextDiag.d === 'diagnostic') {
        if (sevRank(nextDiag.severity) < sevRank(decl.severity)) {
          delta.downgraded_severities.push({
            id: `diagnostic:${key}`,
            from: decl.severity,
            to: nextDiag.severity,
          });
        }
      }
    }
  }

  compareConstraintMaps(prevFacts.constraints, nextFacts.constraints, delta);

  for (const closedPath of prevFacts.closedRecords) {
    if (nextFacts.openRecords.has(closedPath)) {
      delta.reasons.push(`opened closed record at ${closedPath}`);
    }
  }

  const prevCompiled = compileModel(prev, { allowExtensions: prev.extensions });
  const nextCompiled = compileModel(next, { allowExtensions: next.extensions });
  if (prevCompiled.ok && prevCompiled.model && nextCompiled.ok && nextCompiled.model) {
    const prevEnv = prevCompiled.model.linkedEntry.env;
    const nextEnv = nextCompiled.model.linkedEntry.env;

    for (const [name, def] of prevEnv.typeAsts) {
      if (def.params?.length) continue;
      const nextDef = nextEnv.typeAsts.get(name);
      if (!nextDef) {
        delta.reasons.push(`removed declaration: type ${name}`);
        continue;
      }
      const prevRt = prevEnv.resolve({ k: 'named', name, args: [] });
      const nextRt = nextEnv.resolve({ k: 'named', name, args: [] });
      if (!subsumes(nextEnv, nextRt, prevRt)) {
        delta.reasons.push(`widened type: type ${name}`);
      }
    }

    for (const [name, inp] of prevEnv.inputs) {
      const nextInp = nextEnv.inputs.get(name);
      if (!nextInp) {
        delta.reasons.push(`removed declaration: input ${name}`);
        continue;
      }
      const prevRt = prevEnv.resolve(inp.type);
      const nextRt = nextEnv.resolve(nextInp.type);
      if (!subsumes(nextEnv, nextRt, prevRt)) {
        delta.reasons.push(`widened type: input ${name}`);
      }
    }
  }

  return finalizeRuleDelta(delta);
}

function mergeRuleDeltaInto(target: RuleDelta, src: RuleDelta, prefix?: string): void {
  const tag = (s: string) => (prefix ? `${prefix}:${s}` : s);
  for (const r of src.reasons) target.reasons.push(tag(r));
  for (const c of src.added_constraints) target.added_constraints.push(tag(c));
  for (const c of src.removed_constraints) target.removed_constraints.push(tag(c));
  for (const d of src.downgraded_severities) {
    target.downgraded_severities.push({ id: tag(d.id), from: d.from, to: d.to });
  }
  for (const f of src.loosened_frames) target.loosened_frames.push(f);
  for (const i of src.removed_identities) target.removed_identities.push(i);
  for (const e of src.added_extensions) target.added_extensions.push(e);
}

function encIdentityKey(id: IrEntityIdentity): string {
  return JSON.stringify({
    type: id.type,
    key: id.key,
    scope: id.scope,
    ...(id.separator !== undefined ? { separator: id.separator } : {}),
  });
}

function extractDiagSevFromDecls(decls: IrDecl[]): Map<string, IrSeverity> {
  const map = new Map<string, IrSeverity>();
  for (const d of decls) {
    if (d.d === 'diagnostic') map.set(d.name, d.severity);
  }
  return map;
}

function entityInvariantMap(
  list: IrEntityInvariant[],
  diagSev: Map<string, IrSeverity>,
): Map<string, { inv: IrEntityInvariant; severity: IrSeverity }> {
  const map = new Map<string, { inv: IrEntityInvariant; severity: IrSeverity }>();
  for (const inv of list) {
    const key = `entity_invariant:${inv.type}.${inv.name}`;
    const sev = inv.severity ?? resolveTailSeverity(inv.tail, diagSev);
    map.set(key, { inv, severity: sev });
  }
  return map;
}

function compareFramePolicy(
  trName: string,
  prevFrame: IrFramePolicy | undefined,
  nextFrame: IrFramePolicy | undefined,
  delta: RuleDelta,
): void {
  if (!prevFrame) return;
  if (!nextFrame) {
    delta.loosened_frames.push(`${trName}:removed_frame`);
    return;
  }
  if (prevFrame.default === 'preserve_unmentioned' && nextFrame.default === 'allow_all') {
    delta.loosened_frames.push(`${trName}:default_allow_all`);
  }

  const prevMutable = new Map<string, { keys?: string; fields?: Set<string> }>();
  for (const r of prevFrame.mutable_entities ?? []) {
    prevMutable.set(r.type, {
      ...(r.keys_expr ? { keys: encExprFrag(r.keys_expr) } : {}),
      ...(r.fields ? { fields: new Set(r.fields) } : {}),
    });
  }
  const nextMutable = new Map<string, { keys?: string; fields?: Set<string> }>();
  for (const r of nextFrame.mutable_entities ?? []) {
    nextMutable.set(r.type, {
      ...(r.keys_expr ? { keys: encExprFrag(r.keys_expr) } : {}),
      ...(r.fields ? { fields: new Set(r.fields) } : {}),
    });
  }
  for (const [entType, nextRule] of nextMutable) {
    const prevRule = prevMutable.get(entType);
    if (!prevRule) {
      delta.loosened_frames.push(`${trName}:mutable_entities:${entType}`);
      continue;
    }
    if (prevRule.keys !== undefined && nextRule.keys !== prevRule.keys) {
      delta.loosened_frames.push(`${trName}:mutable_entities:${entType}:keys`);
    }
    if (prevRule.fields) {
      if (!nextRule.fields) {
        delta.loosened_frames.push(`${trName}:mutable_entities:${entType}:fields`);
      } else {
        for (const f of nextRule.fields) {
          if (!prevRule.fields.has(f)) {
            delta.loosened_frames.push(`${trName}:mutable_entities:${entType}:field:${f}`);
          }
        }
      }
    }
  }

  const prevAllowAdd = new Set(prevFrame.allow_add ?? []);
  for (const t of nextFrame.allow_add ?? []) {
    if (!prevAllowAdd.has(t)) delta.loosened_frames.push(`${trName}:allow_add:${t}`);
  }
  const prevAllowRemove = new Set(prevFrame.allow_remove ?? []);
  for (const t of nextFrame.allow_remove ?? []) {
    if (!prevAllowRemove.has(t)) delta.loosened_frames.push(`${trName}:allow_remove:${t}`);
  }
  const nextForbidAdd = new Set(nextFrame.forbid_add ?? []);
  for (const t of prevFrame.forbid_add ?? []) {
    if (!nextForbidAdd.has(t)) delta.loosened_frames.push(`${trName}:forbid_add:${t}`);
  }
  const nextForbidRemove = new Set(nextFrame.forbid_remove ?? []);
  for (const t of prevFrame.forbid_remove ?? []) {
    if (!nextForbidRemove.has(t)) delta.loosened_frames.push(`${trName}:forbid_remove:${t}`);
  }
}

/** Compare two `decl-transition/v1` envelopes and detect rule weakening (§2.2). */
export function computeTransitionRuleDelta(
  prev: TransitionIrEnvelope,
  next: TransitionIrEnvelope,
): RuleDelta {
  const delta: RuleDelta = {
    rule_weakened: false,
    reasons: [],
    added_constraints: [],
    removed_constraints: [],
    downgraded_severities: [],
    loosened_frames: [],
    removed_identities: [],
    added_extensions: [],
  };

  mergeRuleDeltaInto(delta, computeModelRuleDelta(prev.state_model, next.state_model), 'state');
  if (prev.event_model && next.event_model) {
    mergeRuleDeltaInto(delta, computeModelRuleDelta(prev.event_model, next.event_model), 'event');
  } else if (prev.event_model && !next.event_model) {
    delta.reasons.push('removed event_model');
  }

  const prevExts = new Set(prev.extensions);
  for (const ext of next.extensions) {
    if (!prevExts.has(ext)) delta.added_extensions.push(ext);
  }
  if (delta.added_extensions.length > 0) {
    delta.reasons.push(
      `added non-portable extensions: ${dedupeSorted(delta.added_extensions).join(', ')}`,
    );
  }

  const nextIdMap = new Map(next.identities.map((id) => [id.type, id]));
  for (const prevId of prev.identities) {
    const nextId = nextIdMap.get(prevId.type);
    if (!nextId || encIdentityKey(prevId) !== encIdentityKey(nextId)) {
      delta.removed_identities.push(prevId.type);
    }
  }

  const prevDiagSev = extractDiagSevFromDecls(prev.diagnostics);
  const nextDiagSev = extractDiagSevFromDecls(next.diagnostics);
  for (const [dName, prevSev] of prevDiagSev) {
    const nextSev = nextDiagSev.get(dName);
    if (nextSev && sevRank(nextSev) < sevRank(prevSev)) {
      delta.downgraded_severities.push({
        id: `diagnostic:${dName}`,
        from: prevSev,
        to: nextSev,
      });
    }
  }

  const prevEi = entityInvariantMap(prev.entity_invariants, prevDiagSev);
  const nextEi = entityInvariantMap(next.entity_invariants, nextDiagSev);
  for (const key of dedupeSorted([...prevEi.keys(), ...nextEi.keys()])) {
    const p = prevEi.get(key);
    const n = nextEi.get(key);
    if (p && !n) {
      delta.removed_constraints.push(key);
      continue;
    }
    if (!p && n) {
      delta.added_constraints.push(key);
      continue;
    }
    if (p && n) {
      if (sevRank(n.severity) < sevRank(p.severity)) {
        delta.downgraded_severities.push({ id: key, from: p.severity, to: n.severity });
      }
      if (p.inv.kind !== n.inv.kind) {
        delta.removed_constraints.push(`${key}[modified]`);
      } else if (p.inv.kind === 'immutable' && n.inv.kind === 'immutable') {
        const nextFields = new Set(n.inv.fields);
        const prevFields = new Set(p.inv.fields);
        if (p.inv.fields.some((f) => !nextFields.has(f))) {
          delta.removed_constraints.push(`${key}[fields]`);
        } else if (n.inv.fields.some((f) => !prevFields.has(f))) {
          delta.added_constraints.push(`${key}[fields]`);
        }
      } else if (p.inv.kind === 'monotonic' && n.inv.kind === 'monotonic') {
        if (p.inv.field !== n.inv.field || p.inv.direction !== n.inv.direction) {
          delta.removed_constraints.push(`${key}[modified]`);
        }
      } else if (
        (p.inv.kind === 'on_matched' || p.inv.kind === 'on_added' || p.inv.kind === 'on_removed') &&
        (n.inv.kind === 'on_matched' || n.inv.kind === 'on_added' || n.inv.kind === 'on_removed')
      ) {
        const pCond = encExprFrag(p.inv.cond);
        const nCond = encExprFrag(n.inv.cond);
        if (pCond !== nCond) {
          if (exprContainsConjunct(n.inv.cond, pCond)) {
            delta.added_constraints.push(`${key}[conjunct]`);
          } else {
            delta.removed_constraints.push(`${key}[modified]`);
          }
        }
      }
    }
  }

  const prevStateFacts: ExtractedModelFacts = {
    diagnostics: prevDiagSev,
    constraints: new Map(),
    closedRecords: new Set(),
    openRecords: new Set(),
  };
  const nextStateFacts: ExtractedModelFacts = {
    diagnostics: nextDiagSev,
    constraints: new Map(),
    closedRecords: new Set(),
    openRecords: new Set(),
  };
  extractFactsFromMembers(prev.state_invariants, 'state_invariant', prevDiagSev, prevStateFacts);
  extractFactsFromMembers(next.state_invariants, 'state_invariant', nextDiagSev, nextStateFacts);
  compareConstraintMaps(prevStateFacts.constraints, nextStateFacts.constraints, delta);

  const nextTrMap = new Map<string, IrTransitionDef>(next.transitions.map((t) => [t.name, t]));
  for (const prevTr of prev.transitions) {
    const nextTr = nextTrMap.get(prevTr.name);
    if (!nextTr) continue;
    const prePrev: ExtractedModelFacts = {
      diagnostics: prevDiagSev,
      constraints: new Map(),
      closedRecords: new Set(),
      openRecords: new Set(),
    };
    const preNext: ExtractedModelFacts = {
      diagnostics: nextDiagSev,
      constraints: new Map(),
      closedRecords: new Set(),
      openRecords: new Set(),
    };
    extractFactsFromMembers(
      prevTr.preconditions,
      `transition:${prevTr.name}.pre`,
      prevDiagSev,
      prePrev,
    );
    extractFactsFromMembers(
      nextTr.preconditions,
      `transition:${nextTr.name}.pre`,
      nextDiagSev,
      preNext,
    );
    compareConstraintMaps(prePrev.constraints, preNext.constraints, delta);

    const postPrev: ExtractedModelFacts = {
      diagnostics: prevDiagSev,
      constraints: new Map(),
      closedRecords: new Set(),
      openRecords: new Set(),
    };
    const postNext: ExtractedModelFacts = {
      diagnostics: nextDiagSev,
      constraints: new Map(),
      closedRecords: new Set(),
      openRecords: new Set(),
    };
    extractFactsFromMembers(
      prevTr.postconditions,
      `transition:${prevTr.name}.post`,
      prevDiagSev,
      postPrev,
    );
    extractFactsFromMembers(
      nextTr.postconditions,
      `transition:${nextTr.name}.post`,
      nextDiagSev,
      postNext,
    );
    compareConstraintMaps(postPrev.constraints, postNext.constraints, delta);

    if (prevTr.event_type && !nextTr.event_type) {
      delta.reasons.push(`removed event_type on transition ${prevTr.name}`);
    }
    compareFramePolicy(prevTr.name, prevTr.frame, nextTr.frame, delta);
  }

  return finalizeRuleDelta(delta);
}

/** Dispatch `computeRuleDelta` uniformly for `IrEnvelope` or `TransitionIrEnvelope`. */
export function computeRuleDelta(
  prev: IrEnvelope | TransitionIrEnvelope,
  next: IrEnvelope | TransitionIrEnvelope,
): RuleDelta {
  const prevIsTr = 'transition_ir_version' in prev;
  const nextIsTr = 'transition_ir_version' in next;
  if (prevIsTr && nextIsTr) return computeTransitionRuleDelta(prev, next);
  if (!prevIsTr && !nextIsTr) return computeModelRuleDelta(prev, next);
  throw new Error('computeRuleDelta cannot compare a model envelope with a transition envelope');
}

// ---------------- audit serialization & chain verification ----------------

function ruleDeltaToCoreValue(d: RuleDelta): CoreValue {
  return cv.obj([
    ['rule_weakened', cv.bool(d.rule_weakened)],
    ['reasons', cv.arr(d.reasons.map(cv.str))],
    ['added_constraints', cv.arr(d.added_constraints.map(cv.str))],
    ['removed_constraints', cv.arr(d.removed_constraints.map(cv.str))],
    [
      'downgraded_severities',
      cv.arr(
        d.downgraded_severities.map((x) =>
          cv.obj([
            ['id', cv.str(x.id)],
            ['from', cv.str(x.from)],
            ['to', cv.str(x.to)],
          ]),
        ),
      ),
    ],
    ['loosened_frames', cv.arr(d.loosened_frames.map(cv.str))],
    ['removed_identities', cv.arr(d.removed_identities.map(cv.str))],
    ['added_extensions', cv.arr(d.added_extensions.map(cv.str))],
  ]);
}

function auditRecordPreimageEntries(r: Omit<AuditRecord, 'entry_hash'>): [string, CoreValue][] {
  const entries: [string, CoreValue][] = [
    ['seq', cv.int(r.seq)],
    ['action', cv.str(r.action)],
    ['tool', cv.str(r.tool)],
  ];
  if (r.target_id !== undefined) entries.push(['target_id', cv.str(r.target_id)]);
  entries.push(['status', cv.str(r.status)]);
  if (r.auth_code !== undefined) entries.push(['auth_code', cv.str(r.auth_code)]);
  if (r.prev_artifact_sha256 !== undefined) {
    entries.push(['prev_artifact_sha256', cv.str(r.prev_artifact_sha256)]);
  }
  if (r.artifact_sha256 !== undefined) entries.push(['artifact_sha256', cv.str(r.artifact_sha256)]);
  entries.push(['args_sha256', cv.str(r.args_sha256)]);
  entries.push(['result_ok', cv.bool(r.result_ok)]);
  if (r.rule_delta !== undefined) entries.push(['rule_delta', ruleDeltaToCoreValue(r.rule_delta)]);
  entries.push(['prev_entry_hash', cv.str(r.prev_entry_hash)]);
  return entries;
}

function auditRecordToCoreValue(r: AuditRecord): CoreValue {
  const entries = auditRecordPreimageEntries(r);
  entries.push(['entry_hash', cv.str(r.entry_hash)]);
  return cv.obj(entries);
}

/** Verify an ordered hash-chained `AuditRecord[]` sequence from `seq = 0`. */
export function verifyAuditChain(records: readonly AuditRecord[]): boolean {
  let prevHash = ZERO_HASH;
  for (let i = 0; i < records.length; i++) {
    const rec = records[i];
    if (rec.seq !== i) return false;
    if (rec.prev_entry_hash !== prevHash) return false;
    const preimage = coreValueToJson(cv.obj(auditRecordPreimageEntries(rec)));
    const expected = sha256Hex([preimage]);
    if (rec.entry_hash !== expected) return false;
    prevHash = rec.entry_hash;
  }
  return true;
}

// ---------------- registry entry types & helpers ----------------

type RegisteredModelEntry = {
  id: string;
  kind: 'model' | 'schema';
  envelope: IrEnvelope;
  model: CompiledModel;
  schema?: CompiledSchema<any, any>;
  contract_sha256: string;
  pinned: boolean;
  portable: boolean;
  source?: string;
  summary: ModelSummary;
  memberKinds: Map<
    string,
    Map<string, 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden'>
  >;
  soleInputName?: string;
};

type RegisteredTransitionEntry = {
  id: string;
  envelope: TransitionIrEnvelope;
  compiled: CompiledTransition<any, any>;
  contract_sha256: string;
  pinned: boolean;
  portable: boolean;
  source?: string;
  inspection: TransitionInspection;
};

function resolvePolicy(p?: AuthorityPolicy): ResolvedAuthorityPolicy {
  return {
    rule_policy: p?.rule_policy ?? 'locked',
    forbid_rule_weakening: p?.forbid_rule_weakening ?? true,
    advertise_locked_policy_tools: p?.advertise_locked_policy_tools ?? false,
    data_policy: p?.data_policy ?? 'validate_and_evaluate',
    extension_policy: {
      allow_non_portable: p?.extension_policy?.allow_non_portable ?? false,
      allowed_extensions: [...(p?.extension_policy?.allowed_extensions ?? [])].sort(cmpLex),
    },
    secret_policy: {
      allow_dynamic_files: p?.secret_policy?.allow_dynamic_files ?? false,
      allowed_roots: [...(p?.secret_policy?.allowed_roots ?? [])].sort(cmpLex),
      redact_paths: [...(p?.secret_policy?.redact_paths ?? [])].sort(cmpLex),
    },
  };
}

function collectMemberKindIndex(
  summary: ModelSummary,
): Map<string, Map<string, 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden'>> {
  const out = new Map<
    string,
    Map<string, 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden'>
  >();
  for (const mod of summary.modules) {
    for (const t of mod.types) {
      let map = out.get(t.name);
      if (!map) {
        map = new Map();
        out.set(t.name, map);
      }
      for (const m of t.members) {
        if (
          m.kind === 'required' ||
          m.kind === 'optional' ||
          m.kind === 'defaulted' ||
          m.kind === 'derived' ||
          m.kind === 'hidden'
        ) {
          map.set(m.name, m.kind);
        }
      }
    }
  }
  return out;
}

function findSoleInputName(summary: ModelSummary): string | undefined {
  const names: string[] = [];
  for (const mod of summary.modules) {
    for (const inp of mod.inputs) names.push(inp.name);
  }
  return names.length === 1 ? names[0] : undefined;
}

function collectIrExtensions(env: IrEnvelope | TransitionIrEnvelope): string[] {
  if ('transition_ir_version' in env) {
    return dedupeSorted([
      ...env.extensions,
      ...env.state_model.extensions,
      ...(env.event_model?.extensions ?? []),
    ]);
  }
  return dedupeSorted(env.extensions);
}

function checkExtensionPolicy(
  extensions: readonly string[],
  policy: ResolvedAuthorityPolicy['extension_policy'],
): { ok: true } | { ok: false; message: string } {
  if (extensions.length === 0) return { ok: true };
  if (!policy.allow_non_portable) {
    return {
      ok: false,
      message: `non-portable extension(s) rejected by extension_policy: ${extensions.join(', ')}`,
    };
  }
  const allowed = new Set(policy.allowed_extensions);
  const denied = extensions.filter((e) => !allowed.has(e));
  if (denied.length > 0) {
    return {
      ok: false,
      message: `extension(s) not in allowed_extensions: ${denied.join(', ')}`,
    };
  }
  return { ok: true };
}

const PATH_BEARING_ARG_KEYS = new Set([
  'file',
  'path',
  'source_path',
  'model_path',
  'transition_path',
  'uri',
]);

function checkSecretPolicy(
  argsCore: CoreValue,
  policy: ResolvedAuthorityPolicy['secret_policy'],
): { ok: true } | { ok: false; message: string } {
  const scanEnvDirectives = (val: CoreValue): string | null => {
    switch (val.k) {
      case 'string': {
        const lower = val.v.trim().toLowerCase();
        if (lower.startsWith('$env:') || lower.startsWith('env://')) {
          return `environment/secret directive in tool argument is forbidden: ${val.v}`;
        }
        return null;
      }
      case 'array':
        for (const it of val.items) {
          const hit = scanEnvDirectives(it);
          if (hit) return hit;
        }
        return null;
      case 'object':
        for (const [, v] of val.entries) {
          const hit = scanEnvDirectives(v);
          if (hit) return hit;
        }
        return null;
      default:
        return null;
    }
  };
  const envHit = scanEnvDirectives(argsCore);
  if (envHit) return { ok: false, message: envHit };

  if (argsCore.k === 'object') {
    for (const [k, v] of argsCore.entries) {
      if (!PATH_BEARING_ARG_KEYS.has(k) || v.k !== 'string' || v.v.length === 0) continue;
      if (!policy.allow_dynamic_files) {
        return {
          ok: false,
          message: `dynamic host path argument "${k}" denied by secret_policy`,
        };
      }
      if (v.v.includes('..')) {
        return {
          ok: false,
          message: `path traversal in "${k}" denied by secret_policy`,
        };
      }
      const inRoot =
        policy.allowed_roots.length > 0 &&
        policy.allowed_roots.some(
          (root) => v.v === root || v.v.startsWith(root.endsWith('/') ? root : `${root}/`),
        );
      if (!inRoot) {
        return {
          ok: false,
          message: `host path in "${k}" is outside secret_policy.allowed_roots`,
        };
      }
      if (policy.redact_paths.some((rp) => v.v === rp || v.v.startsWith(`${rp}/`))) {
        return {
          ok: false,
          message: `host path in "${k}" matches secret_policy.redact_paths`,
        };
      }
    }
  }
  return { ok: true };
}

function splitRedactSegs(s: string): string[] | null {
  const out: string[] = [];
  let i = 0;
  if (s.startsWith('$.')) {
    out.push('$');
    i = 2;
  } else if (s === '$') {
    return ['$'];
  } else if (s.startsWith('$[')) {
    out.push('$');
    i = 1;
  }
  while (i < s.length) {
    if (s[i] === '.') {
      i += 1;
      continue;
    }
    if (s[i] === '[') {
      const j = s.indexOf(']', i);
      if (j < 0) return null;
      let inner = s.slice(i + 1, j);
      if (inner.startsWith('"') && inner.endsWith('"')) {
        try {
          inner = String(JSON.parse(inner));
        } catch {
          return null;
        }
      }
      out.push(inner);
      i = j + 1;
      continue;
    }
    const nextDot = s.indexOf('.', i);
    const nextBrk = s.indexOf('[', i);
    const end =
      nextDot >= 0 && nextBrk >= 0
        ? Math.min(nextDot, nextBrk)
        : nextDot >= 0
          ? nextDot
          : nextBrk >= 0
            ? nextBrk
            : s.length;
    if (end === i) return null;
    out.push(s.slice(i, end));
    i = end;
  }
  return out;
}

function redactPatternMatches(pattern: string, path: string): boolean {
  if (pattern === path) return true;
  if (path.startsWith(`${pattern}.`) || path.startsWith(`${pattern}[`)) return true;
  if (!pattern.includes('*')) return false;
  const pSegs = splitRedactSegs(pattern);
  const cSegs = splitRedactSegs(path);
  if (!pSegs || !cSegs || pSegs.length > cSegs.length) return false;
  for (let i = 0; i < pSegs.length; i++) {
    if (pSegs[i] === '*') continue;
    if (pSegs[i] !== cSegs[i]) return false;
  }
  return true;
}

function redactCoreValue(
  val: CoreValue,
  segs: Seg[],
  redactPatterns: readonly string[],
  outPaths: Set<string>,
): CoreValue {
  if (redactPatterns.length === 0) return val;
  const p = pathStr(segs);
  if (redactPatterns.some((pat) => redactPatternMatches(pat, p))) {
    outPaths.add(p);
    return cv.str('[REDACTED]');
  }
  switch (val.k) {
    case 'array':
      return cv.arr(
        val.items.map((item, idx) =>
          redactCoreValue(item, [...segs, idx], redactPatterns, outPaths),
        ),
      );
    case 'object':
      return cv.obj(
        val.entries.map(([k, v]) => [
          k,
          redactCoreValue(v, [...segs, k], redactPatterns, outPaths),
        ]),
      );
    default:
      return val;
  }
}

// ---------------- canonical CoreValue encoders for tool outputs ----------------

function coreDiagToAgentDiag(d: CoreDiagnostic): AgentDiagnostic {
  const out: AgentDiagnostic = {
    file: d.file,
    ...(d.code !== undefined ? { code: d.code } : {}),
    ...(d.id !== undefined ? { id: d.id } : {}),
    severity: d.severity,
    message: d.message,
    path: d.path,
    ...(d.location ? { location: d.location } : {}),
  };
  return out;
}

function agentDiagToCoreValue(d: AgentDiagnostic): CoreValue {
  const entries: [string, CoreValue][] = [['file', cv.str(d.file)]];
  if (d.code !== undefined) entries.push(['code', cv.str(d.code)]);
  if (d.id !== undefined) entries.push(['id', cv.str(d.id)]);
  entries.push(['severity', cv.str(d.severity)]);
  entries.push(['message', cv.str(d.message)]);
  entries.push(['path', cv.str(d.path)]);
  if (d.location !== undefined) {
    entries.push([
      'location',
      cv.obj([
        ['file', cv.str(d.location.file)],
        ['line', cv.int(d.location.line)],
        ['col', cv.int(d.location.col)],
      ]),
    ]);
  }
  if (d.rule_node_id !== undefined) entries.push(['rule_node_id', cv.str(d.rule_node_id)]);
  return cv.obj(entries);
}

function transitionIssueToCoreValue(i: TransitionIssue): CoreValue {
  const entries: [string, CoreValue][] = [['phase', cv.str(i.phase)]];
  if (i.code !== undefined) entries.push(['code', cv.str(i.code)]);
  if (i.id !== undefined) entries.push(['id', cv.str(i.id)]);
  entries.push(['severity', cv.str(i.severity)]);
  entries.push(['message', cv.str(i.message)]);
  entries.push(['path', cv.str(i.path)]);
  entries.push(['decl_path', cv.str(i.decl_path)]);
  if (i.before_path !== undefined) entries.push(['before_path', cv.str(i.before_path)]);
  if (i.after_path !== undefined) entries.push(['after_path', cv.str(i.after_path)]);
  if (i.event_path !== undefined) entries.push(['event_path', cv.str(i.event_path)]);
  if (i.entity !== undefined) {
    entries.push([
      'entity',
      cv.obj([
        ['type', cv.str(i.entity.type)],
        ['key', cv.str(i.entity.key)],
      ]),
    ]);
  }
  return cv.obj(entries);
}

function stateDiffToCoreValue(diff: StateDiff): CoreValue {
  const entityItemToCv = (it: StateDiff['changes'][number]): CoreValue =>
    cv.obj([
      ['type', cv.str(it.type)],
      ['key', cv.str(it.key)],
      ['status', cv.str(it.status)],
      ['moved', cv.bool(it.moved)],
      ['modified', cv.bool(it.modified)],
      ['before_path', it.before_path !== null ? cv.str(it.before_path) : cv.null()],
      ['after_path', it.after_path !== null ? cv.str(it.after_path) : cv.null()],
      ['modified_fields', cv.arr(it.modified_fields.map(cv.str))],
    ]);
  const byTypeEntries: [string, CoreValue][] = Object.keys(diff.by_type)
    .sort(cmpLex)
    .map((tName) => {
      const grp = diff.by_type[tName];
      return [
        tName,
        cv.obj([
          ['added', cv.arr(grp.added.map(entityItemToCv))],
          ['removed', cv.arr(grp.removed.map(entityItemToCv))],
          ['moved', cv.arr(grp.moved.map(entityItemToCv))],
          ['modified', cv.arr(grp.modified.map(entityItemToCv))],
          ['unchanged', cv.arr(grp.unchanged.map(entityItemToCv))],
        ]),
      ];
    });
  return cv.obj([
    ['ok', cv.bool(diff.ok)],
    ['stuttering', cv.bool(diff.stuttering)],
    ['has_changes', cv.bool(diff.has_changes)],
    ['before_hash', cv.str(diff.before_hash)],
    ['after_hash', cv.str(diff.after_hash)],
    ['by_type', cv.obj(byTypeEntries)],
    ['changes', cv.arr(diff.changes.map(entityItemToCv))],
    ['issues', cv.arr(diff.issues.map(transitionIssueToCoreValue))],
  ]);
}

function modelSummaryToCoreValue(s: ModelSummary): CoreValue {
  return cv.obj([
    ['ir_version', cv.str(s.ir_version)],
    ['entry', cv.str(s.entry)],
    ['portable', cv.bool(s.portable)],
    [
      'modules',
      cv.arr(
        s.modules.map((mod) =>
          cv.obj([
            ['id', cv.str(mod.id)],
            [
              'types',
              cv.arr(
                mod.types.map((t) =>
                  cv.obj([
                    ['name', cv.str(t.name)],
                    ['exported', cv.bool(t.exported)],
                    ['params', cv.arr(t.params.map(cv.str))],
                    ['kind', cv.str(t.kind)],
                    ['open', cv.bool(t.open)],
                    [
                      'members',
                      cv.arr(
                        t.members.map((m) =>
                          cv.obj([
                            ['name', cv.str(m.name)],
                            ['kind', cv.str(m.kind)],
                            ['has_type', cv.bool(m.has_type)],
                          ]),
                        ),
                      ),
                    ],
                    [
                      'refs',
                      cv.arr(
                        t.refs.map((r) =>
                          cv.obj([
                            ['member', cv.str(r.member)],
                            ['target', cv.str(r.target)],
                          ]),
                        ),
                      ),
                    ],
                    [
                      'referrers',
                      cv.arr(
                        t.referrers.map((r) =>
                          cv.obj([
                            ['in_member', cv.str(r.in_member)],
                            ['source_type', cv.str(r.source_type)],
                            ['source_member', cv.str(r.source_member)],
                          ]),
                        ),
                      ),
                    ],
                    [
                      'constraints',
                      cv.arr(
                        t.constraints.map((c) =>
                          cv.obj([
                            ['name', cv.str(c.name)],
                            ['severity', cv.str(c.severity)],
                          ]),
                        ),
                      ),
                    ],
                  ]),
                ),
              ),
            ],
            [
              'inputs',
              cv.arr(
                mod.inputs.map((i) =>
                  cv.obj([
                    ['name', cv.str(i.name)],
                    ['exported', cv.bool(i.exported)],
                    ['has_fallback', cv.bool(i.has_fallback)],
                  ]),
                ),
              ),
            ],
            [
              'outputs',
              cv.arr(
                mod.outputs.map((o) =>
                  cv.obj([
                    ['name', cv.str(o.name)],
                    ['exported', cv.bool(o.exported)],
                  ]),
                ),
              ),
            ],
            [
              'diagnostics',
              cv.arr(
                mod.diagnostics.map((d) =>
                  cv.obj([
                    ['name', cv.str(d.name)],
                    ['severity', cv.str(d.severity)],
                    ['exported', cv.bool(d.exported)],
                  ]),
                ),
              ),
            ],
          ]),
        ),
      ),
    ],
  ]);
}

function refEdgeToCoreValue(r: RuntimeRefEdge): CoreValue {
  const entries: [string, CoreValue][] = [
    ['from', cv.str(r.from)],
    ['member', cv.str(r.member)],
    ['slotPath', cv.str(r.slotPath)],
    ['to', cv.str(r.to)],
  ];
  if (r.targetType !== undefined) entries.push(['targetType', cv.str(r.targetType)]);
  return cv.obj(entries);
}

// ---------------- canonical tool catalog & name normalization ----------------

const CANONICAL_TOOL_NAMES = [
  'registry_list',
  'model_describe',
  'model_validate',
  'model_evaluate',
  'model_explain',
  'model_impact',
  'transition_describe',
  'transition_check',
  'transition_apply',
  'policy_register_model',
  'policy_register_transition',
  'audit_log',
] as const;

type CanonicalToolName = (typeof CANONICAL_TOOL_NAMES)[number];

const DOTTED_ALIASES: Record<string, CanonicalToolName> = {
  'registry.list': 'registry_list',
  'model.describe': 'model_describe',
  'model.validate': 'model_validate',
  'model.evaluate': 'model_evaluate',
  'model.explain': 'model_explain',
  'model.impact': 'model_impact',
  'transition.describe': 'transition_describe',
  'transition.check': 'transition_check',
  'transition.apply': 'transition_apply',
  'policy.register_model': 'policy_register_model',
  'policy.register_transition': 'policy_register_transition',
  'audit.log': 'audit_log',
};

/** Normalize canonical underscore names and Strategy §8.1 dotted aliases (`model.validate` -> `model_validate`). */
export function normalizeToolName(rawName: string): CanonicalToolName | null {
  if ((CANONICAL_TOOL_NAMES as readonly string[]).includes(rawName)) {
    return rawName as CanonicalToolName;
  }
  return DOTTED_ALIASES[rawName] ?? null;
}

type ToolSpecMeta = {
  name: CanonicalToolName;
  description: string;
  annotations: McpToolAnnotations;
  inputSchema: Record<string, unknown>;
};

const TOOL_SPECS: readonly ToolSpecMeta[] = [
  {
    name: 'registry_list',
    description:
      'List all registered models, schemas, and state transitions with their SHA-256 contract digests, pin flags, and portability flags.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      properties: {},
      additionalProperties: false,
    },
  },
  {
    name: 'model_describe',
    description:
      'Inspect a registered model or schema summary, dependency counts, and optional Draft 2020-12 JSON Schema with semantic loss report.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['model_id'],
      properties: {
        model_id: { type: 'string', description: 'Registered model or schema identifier.' },
        include_json_schema: {
          type: 'boolean',
          description: 'Include generated Draft 2020-12 JSON Schema and loss report.',
        },
        include_dependencies: {
          type: 'boolean',
          description: 'Include static dependency overview (defaults to true).',
        },
        loss_policy: {
          type: 'string',
          enum: ['annotate', 'reject', 'strip', 'report', 'strict', 'embed'],
          description: 'Loss handling policy when exporting JSON Schema.',
        },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'model_validate',
    description:
      'Validate input documents or value payloads against a registered model/schema using exact Decl type, constraint, ref<T>, and $referrers checks.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['model_id'],
      properties: {
        model_id: { type: 'string' },
        inputs: { type: 'object', additionalProperties: true },
        input_json: { type: 'object', additionalProperties: { type: 'string' } },
        value: {},
        value_json: { type: 'string' },
        fail_on_warn: { type: 'boolean' },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'model_evaluate',
    description:
      'Evaluate a registered model/schema with defaults and derived members, returning canonical lossless outputs_json and decoded outputs.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['model_id'],
      properties: {
        model_id: { type: 'string' },
        inputs: { type: 'object', additionalProperties: true },
        input_json: { type: 'object', additionalProperties: { type: 'string' } },
        value: {},
        value_json: { type: 'string' },
        outputs: { type: 'array', items: { type: 'string' } },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'model_explain',
    description:
      'Explain validation or constraint failures by tracing dependency reads, ref<T>/$referrers edges, and editable_inputs (excluding derived/hidden fields).',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['model_id'],
      properties: {
        model_id: { type: 'string' },
        inputs: { type: 'object', additionalProperties: true },
        input_json: { type: 'object', additionalProperties: { type: 'string' } },
        value: {},
        value_json: { type: 'string' },
        target_path: { type: 'string' },
        diagnostic_id: { type: 'string' },
        max_depth: { type: 'integer', minimum: 1 },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'model_impact',
    description:
      'Compute static symbol blast radius or runtime slot blast radius including affected constraints and inbound ref<T>/$referrers edges.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['model_id'],
      properties: {
        model_id: { type: 'string' },
        changed_paths: { type: 'array', items: { type: 'string' } },
        symbol_ids: { type: 'array', items: { type: 'string' } },
        inputs: { type: 'object', additionalProperties: true },
        input_json: { type: 'object', additionalProperties: { type: 'string' } },
        value: {},
        value_json: { type: 'string' },
        transitive: { type: 'boolean' },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'transition_describe',
    description:
      'Inspect a registered CompiledTransition state-transition contract including identities, transitions, frame policies, and invariants.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['transition_id'],
      properties: {
        transition_id: { type: 'string' },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'transition_check',
    description:
      'Verify a single transition step, pure state-pair invariants, bounded trace, or 3-way semantic merge against a registered transition contract.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['transition_id'],
      properties: {
        transition_id: { type: 'string' },
        operation: { type: 'string', enum: ['check', 'invariants', 'trace', 'merge'] },
        transition: { type: 'string' },
        incremental: { type: 'boolean' },
        enforce_deterministic_match: { type: 'boolean' },
        before: {},
        before_json: { type: 'string' },
        event: {},
        event_json: { type: 'string' },
        after: {},
        after_json: { type: 'string' },
        states: { type: 'array' },
        states_json: { type: 'array', items: { type: 'string' } },
        steps: { type: 'array' },
        base: {},
        base_json: { type: 'string' },
        left: {},
        left_json: { type: 'string' },
        right: {},
        right_json: { type: 'string' },
        policy: { type: 'string' },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'transition_apply',
    description:
      'Purely execute a functional transition or simulate a multi-step trace, returning canonical after_state_json, hashes, diff, and diagnostics.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['transition_id'],
      properties: {
        transition_id: { type: 'string' },
        operation: { type: 'string', enum: ['apply', 'simulate_trace'] },
        transition: { type: 'string' },
        incremental: { type: 'boolean' },
        before: {},
        before_json: { type: 'string' },
        event: {},
        event_json: { type: 'string' },
        steps: { type: 'array' },
        stop_on_error: { type: 'boolean' },
        max_steps: { type: 'integer', minimum: 0 },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'policy_register_model',
    description:
      'Register or replace a decl-ir/v1 model envelope subject to AuthorityPolicy, SHA-256 pinning, and anti-rule-weakening checks.',
    annotations: {
      readOnlyHint: false,
      destructiveHint: true,
      idempotentHint: false,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['model_id', 'model_ir_json'],
      properties: {
        model_id: { type: 'string' },
        model_ir_json: { type: 'string' },
        pinned: { type: 'boolean' },
        expected_sha256: { type: 'string' },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'policy_register_transition',
    description:
      'Register or replace a decl-transition/v1 contract subject to AuthorityPolicy, SHA-256 pinning, and anti-rule-weakening checks.',
    annotations: {
      readOnlyHint: false,
      destructiveHint: true,
      idempotentHint: false,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      required: ['transition_id', 'transition_ir_json'],
      properties: {
        transition_id: { type: 'string' },
        transition_ir_json: { type: 'string' },
        pinned: { type: 'boolean' },
        expected_sha256: { type: 'string' },
      },
      additionalProperties: false,
    },
  },
  {
    name: 'audit_log',
    description:
      'Return the deterministic SHA-256 hash-chained audit trail with chain_valid verification and allowed/denied/error counters.',
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
    inputSchema: {
      type: 'object',
      properties: {
        since_seq: { type: 'integer', minimum: 0 },
        limit: { type: 'integer', minimum: 1 },
      },
      additionalProperties: false,
    },
  },
];

function buildStaticOverview(graph: StaticDependencyGraph): CoreValue {
  const inputs: string[] = [];
  const outputs: string[] = [];
  const constraints: string[] = [];
  for (const n of graph.nodes) {
    if (n.kind === 'input') inputs.push(n.id);
    else if (n.kind === 'output') outputs.push(n.id);
    else if (n.kind === 'assert') constraints.push(n.id);
  }
  return cv.obj([
    ['node_count', cv.int(graph.nodes.length)],
    ['edge_count', cv.int(graph.edges.length)],
    ['inputs', cv.arr(dedupeSorted(inputs).map(cv.str))],
    ['outputs', cv.arr(dedupeSorted(outputs).map(cv.str))],
    ['constraints', cv.arr(dedupeSorted(constraints).map(cv.str))],
  ]);
}

function transitionInspectionToCoreValue(
  env: TransitionIrEnvelope,
  insp: TransitionInspection,
): CoreValue {
  const frameByTr = new Map<string, IrFramePolicy | undefined>(
    env.transitions.map((t) => [t.name, t.frame]),
  );
  const transitionsEntries: [string, CoreValue][] = insp.transition_names.map((name) => {
    const tr = insp.transitions[name];
    const frame = frameByTr.get(name);
    const items: [string, CoreValue][] = [
      ['kind', cv.str(tr.kind)],
      ['has_compute', cv.bool(tr.has_compute)],
      ['preconditions', cv.arr(tr.preconditions.map(cv.str))],
      ['postconditions', cv.arr(tr.postconditions.map(cv.str))],
      ['has_frame', cv.bool(tr.has_frame)],
    ];
    if (frame) {
      const fEntries: [string, CoreValue][] = [['default', cv.str(frame.default)]];
      if (frame.mutable_entities) {
        fEntries.push([
          'mutable_entities',
          cv.arr(
            frame.mutable_entities.map((m) =>
              cv.obj([
                ['type', cv.str(m.type)],
                ...(m.fields
                  ? [['fields', cv.arr(m.fields.map(cv.str))] as [string, CoreValue]]
                  : []),
              ]),
            ),
          ),
        ]);
      }
      if (frame.allow_add) fEntries.push(['allow_add', cv.arr(frame.allow_add.map(cv.str))]);
      if (frame.forbid_add) fEntries.push(['forbid_add', cv.arr(frame.forbid_add.map(cv.str))]);
      if (frame.allow_remove)
        fEntries.push(['allow_remove', cv.arr(frame.allow_remove.map(cv.str))]);
      if (frame.forbid_remove) {
        fEntries.push(['forbid_remove', cv.arr(frame.forbid_remove.map(cv.str))]);
      }
      items.push(['frame', cv.obj(fEntries)]);
    }
    return [name, cv.obj(items)];
  });

  return cv.obj([
    ['transition_ir_version', cv.str(insp.transition_ir_version)],
    ['name', cv.str(insp.name)],
    ['state_type', cv.str(insp.state_type)],
    [
      'identities',
      cv.arr(
        insp.identities.map((id) =>
          cv.obj([
            ['type', cv.str(id.type)],
            ['key', cv.arr(id.key.map(cv.str))],
            ['scope', cv.str(id.scope)],
            ...(id.separator !== undefined
              ? [['separator', cv.str(id.separator)] as [string, CoreValue]]
              : []),
          ]),
        ),
      ),
    ],
    ['transition_names', cv.arr(insp.transition_names.map(cv.str))],
    ['transitions', cv.obj(transitionsEntries)],
    [
      'entity_invariants',
      cv.arr(
        insp.entity_invariants.map((ei) =>
          cv.obj([
            ['kind', cv.str(ei.kind)],
            ['name', cv.str(ei.name)],
            ['type', cv.str(ei.type)],
          ]),
        ),
      ),
    ],
    ['state_invariants', cv.arr(insp.state_invariants.map(cv.str))],
    ['state_summary', modelSummaryToCoreValue(insp.state_summary)],
  ]);
}

function splitSlotPath(slotPath: string): { instPath: string; member: string } | null {
  try {
    const segs = parsePath(slotPath, '$');
    if (segs.length < 2) return null;
    const last = segs[segs.length - 1];
    const member = typeof last === 'string' ? last : typeof last === 'object' ? last.key : null;
    if (typeof member !== 'string' || member === '$') return null;
    const instPath = pathStr(segs.slice(0, -1));
    return { instPath, member };
  } catch {
    const dot = slotPath.lastIndexOf('.');
    if (dot <= 0 || dot >= slotPath.length - 1) return null;
    return { instPath: slotPath.slice(0, dot), member: slotPath.slice(dot + 1) };
  }
}

function normalizeCandidateRuntimePath(rawPath: string, entry: RegisteredModelEntry): string {
  const norm = normalizeTracePath(rawPath, entry.kind === 'schema' ? '__value' : undefined);
  if (entry.kind === 'model' && entry.soleInputName && norm.startsWith('$.')) {
    return `${entry.soleInputName}${norm.slice(1)}`;
  }
  return norm;
}

// ---------------- AgentWorkspace ----------------

export class AgentWorkspace {
  private policyConfig: ResolvedAuthorityPolicy;
  private readonly models = new Map<string, RegisteredModelEntry>();
  private readonly transitions = new Map<string, RegisteredTransitionEntry>();
  private readonly audit: AuditRecord[] = [];
  private lastHash: string = ZERO_HASH;

  constructor(options?: { policy?: AuthorityPolicy }) {
    this.policyConfig = resolvePolicy(options?.policy);
  }

  /** Return a shallow snapshot of the active resolved authority policy. */
  policy(): ResolvedAuthorityPolicy {
    return {
      ...this.policyConfig,
      extension_policy: {
        allow_non_portable: this.policyConfig.extension_policy.allow_non_portable,
        allowed_extensions: [...this.policyConfig.extension_policy.allowed_extensions],
      },
      secret_policy: {
        allow_dynamic_files: this.policyConfig.secret_policy.allow_dynamic_files,
        allowed_roots: [...this.policyConfig.secret_policy.allowed_roots],
        redact_paths: [...this.policyConfig.secret_policy.redact_paths],
      },
    };
  }

  /** Replace/seal the authority policy (intended for host setup prior to exposing tools). */
  setPolicy(policy: AuthorityPolicy): void {
    this.policyConfig = resolvePolicy(policy);
  }

  /** Return an immutable copy of recorded audit log entries. */
  auditRecords(): AuditRecord[] {
    return this.audit.map((r) => ({ ...r }));
  }

  /** Recompute every `prev_entry_hash` and `entry_hash` from `seq = 0`. */
  verifyAuditChain(): boolean {
    return verifyAuditChain(this.audit);
  }

  private appendAudit(
    entry: Omit<AuditRecord, 'seq' | 'prev_entry_hash' | 'entry_hash'>,
  ): AuditRecord {
    const base: Omit<AuditRecord, 'entry_hash'> = {
      seq: this.audit.length,
      action: entry.action,
      tool: entry.tool,
      ...(entry.target_id !== undefined ? { target_id: entry.target_id } : {}),
      status: entry.status,
      ...(entry.auth_code !== undefined ? { auth_code: entry.auth_code } : {}),
      ...(entry.prev_artifact_sha256 !== undefined
        ? { prev_artifact_sha256: entry.prev_artifact_sha256 }
        : {}),
      ...(entry.artifact_sha256 !== undefined ? { artifact_sha256: entry.artifact_sha256 } : {}),
      args_sha256: entry.args_sha256,
      result_ok: entry.result_ok,
      ...(entry.rule_delta !== undefined ? { rule_delta: entry.rule_delta } : {}),
      prev_entry_hash: this.lastHash,
    };
    const preimage = coreValueToJson(cv.obj(auditRecordPreimageEntries(base)));
    const entry_hash = sha256Hex([preimage]);
    const full: AuditRecord = { ...base, entry_hash };
    this.audit.push(full);
    this.lastHash = entry_hash;
    return full;
  }

  /** Host preload registration of a `CompiledModel`, `IrEnvelope`, or canonical IR JSON text. */
  registerModel(
    id: string,
    modelOrIr: CompiledModel | IrEnvelope | string,
    opts?: RegisterArtifactOptions,
  ): { id: string; contract_sha256: string; portable: boolean } {
    if (!id) throw new Error('model id must be non-empty');
    let envelope: IrEnvelope;
    let compiled: CompiledModel | undefined;
    if (modelOrIr instanceof CompiledModel) {
      envelope = modelOrIr.envelope;
      compiled = modelOrIr;
    } else if (typeof modelOrIr === 'string') {
      const parsed = parseIr(modelOrIr, opts?.source ?? `<model:${id}>`);
      if (!parsed.ok || !parsed.envelope) {
        throw new Error(parsed.diagnostics[0]?.message ?? 'invalid IR JSON');
      }
      envelope = parsed.envelope;
    } else {
      const diags = validateIrEnvelope(modelOrIr, opts?.source ?? `<model:${id}>`);
      if (diags.length) throw new Error(diags[0].message);
      envelope = modelOrIr;
    }

    const exts = collectIrExtensions(envelope);
    const extCheck = checkExtensionPolicy(exts, this.policyConfig.extension_policy);
    if (!extCheck.ok) throw new Error(`AUTH_EXTENSION_DENIED: ${extCheck.message}`);

    const canonicalIr = serializeIr(envelope);
    const contract_sha256 = sha256Hex([canonicalIr]);
    if (opts?.expectedSha256 && opts.expectedSha256 !== contract_sha256) {
      throw new Error(
        `AUTH_HASH_MISMATCH: expected ${opts.expectedSha256}, got ${contract_sha256}`,
      );
    }

    if (!compiled) {
      const cRes = compileModel(envelope, {
        allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
      });
      if (!cRes.ok || !cRes.model) {
        throw new Error(cRes.diagnostics[0]?.message ?? 'model compilation failed');
      }
      compiled = cRes.model;
    }

    const summary = compiled.inspect();
    const prev = this.models.get(id);
    const entry: RegisteredModelEntry = {
      id,
      kind: 'model',
      envelope,
      model: compiled,
      contract_sha256,
      pinned: opts?.pinned ?? true,
      portable: summary.portable,
      ...(opts?.source ? { source: opts.source } : {}),
      summary,
      memberKinds: collectMemberKindIndex(summary),
      soleInputName: findSoleInputName(summary),
    };
    this.models.set(id, entry);
    this.appendAudit({
      action: 'init_register',
      tool: 'init_register_model',
      target_id: id,
      status: 'allowed',
      ...(prev ? { prev_artifact_sha256: prev.contract_sha256 } : {}),
      artifact_sha256: contract_sha256,
      args_sha256: sha256Hex([coreValueToJson(cv.obj([['id', cv.str(id)]]))]),
      result_ok: true,
    });
    return { id, contract_sha256, portable: summary.portable };
  }

  /** Host preload registration of a `CompiledSchema` or Draft 2020-12 JSON Schema object. */
  registerSchema(
    id: string,
    schemaOrJson: CompiledSchema<any, any> | Record<string, unknown>,
    opts?: RegisterArtifactOptions,
  ): { id: string; contract_sha256: string; portable: boolean } {
    if (!id) throw new Error('schema id must be non-empty');
    let schema: CompiledSchema<any, any>;
    let model: CompiledModel;
    let envelope: IrEnvelope;
    if (schemaOrJson instanceof CompiledSchema) {
      schema = schemaOrJson;
      model = schema.model();
      envelope = schema.toIr();
    } else {
      const converted = fromJsonSchema(schemaOrJson, { moduleId: id });
      model = converted.model;
      envelope = model.envelope;
      const cRes = compileModel(envelope, {
        allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
      });
      if (!cRes.ok || !cRes.model) {
        throw new Error(cRes.diagnostics[0]?.message ?? 'schema compilation failed');
      }
      model = cRes.model;
      schema = new CompiledSchema(
        model,
        envelope,
        {
          ir: { k: 'named', name: id, args: [] },
          meta: { kind: 'object' },
        } as any,
        new Map(),
        undefined,
        'core',
        false,
        undefined,
      );
    }

    const exts = collectIrExtensions(envelope);
    const extCheck = checkExtensionPolicy(exts, this.policyConfig.extension_policy);
    if (!extCheck.ok) throw new Error(`AUTH_EXTENSION_DENIED: ${extCheck.message}`);

    const canonicalIr = serializeIr(envelope);
    const contract_sha256 = sha256Hex([canonicalIr]);
    if (opts?.expectedSha256 && opts.expectedSha256 !== contract_sha256) {
      throw new Error(
        `AUTH_HASH_MISMATCH: expected ${opts.expectedSha256}, got ${contract_sha256}`,
      );
    }

    const summary = model.inspect();
    const prev = this.models.get(id);
    const entry: RegisteredModelEntry = {
      id,
      kind: 'schema',
      envelope,
      model,
      schema,
      contract_sha256,
      pinned: opts?.pinned ?? true,
      portable: summary.portable,
      ...(opts?.source ? { source: opts.source } : {}),
      summary,
      memberKinds: collectMemberKindIndex(summary),
      soleInputName: '__value',
    };
    this.models.set(id, entry);
    this.appendAudit({
      action: 'init_register',
      tool: 'init_register_schema',
      target_id: id,
      status: 'allowed',
      ...(prev ? { prev_artifact_sha256: prev.contract_sha256 } : {}),
      artifact_sha256: contract_sha256,
      args_sha256: sha256Hex([coreValueToJson(cv.obj([['id', cv.str(id)]]))]),
      result_ok: true,
    });
    return { id, contract_sha256, portable: summary.portable };
  }

  /** Host preload registration of a `CompiledTransition`, `TransitionIrEnvelope`, or IR JSON string. */
  registerTransition(
    id: string,
    trOrIr: CompiledTransition<any, any> | TransitionIrEnvelope | string,
    opts?: RegisterArtifactOptions,
  ): { id: string; contract_sha256: string; portable: boolean } {
    if (!id) throw new Error('transition id must be non-empty');
    let envelope: TransitionIrEnvelope;
    let compiled: CompiledTransition<any, any>;
    if (trOrIr instanceof CompiledTransition) {
      compiled = trOrIr;
      envelope = trOrIr.toIr();
    } else if (typeof trOrIr === 'string') {
      const parsed = parseTransitionIr(trOrIr, {
        allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
      });
      if (!parsed.ok || !parsed.envelope) {
        throw new Error(parsed.diagnostics[0]?.message ?? 'invalid transition IR JSON');
      }
      envelope = parsed.envelope;
      compiled = compileTransition(envelope, {
        allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
      });
    } else {
      envelope = trOrIr;
      compiled = compileTransition(envelope, {
        allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
      });
    }

    const exts = collectIrExtensions(envelope);
    const extCheck = checkExtensionPolicy(exts, this.policyConfig.extension_policy);
    if (!extCheck.ok) throw new Error(`AUTH_EXTENSION_DENIED: ${extCheck.message}`);

    const canonicalIr = serializeTransitionIr(envelope);
    const contract_sha256 = sha256Hex([canonicalIr]);
    if (opts?.expectedSha256 && opts.expectedSha256 !== contract_sha256) {
      throw new Error(
        `AUTH_HASH_MISMATCH: expected ${opts.expectedSha256}, got ${contract_sha256}`,
      );
    }

    const portable = exts.length === 0;
    const prev = this.transitions.get(id);
    const entry: RegisteredTransitionEntry = {
      id,
      envelope,
      compiled,
      contract_sha256,
      pinned: opts?.pinned ?? true,
      portable,
      ...(opts?.source ? { source: opts.source } : {}),
      inspection: compiled.inspect(),
    };
    this.transitions.set(id, entry);
    this.appendAudit({
      action: 'init_register',
      tool: 'init_register_transition',
      target_id: id,
      status: 'allowed',
      ...(prev ? { prev_artifact_sha256: prev.contract_sha256 } : {}),
      artifact_sha256: contract_sha256,
      args_sha256: sha256Hex([coreValueToJson(cv.obj([['id', cv.str(id)]]))]),
      result_ok: true,
    });
    return { id, contract_sha256, portable };
  }

  /** Export tool schemas formatted for MCP (`mcp`), OpenAI (`openai`), or Anthropic (`anthropic`). */
  toToolDefinitions(format?: 'mcp'): McpToolDefinition[];
  toToolDefinitions(format: 'openai'): OpenAiToolDefinition[];
  toToolDefinitions(format: 'anthropic'): AnthropicToolDefinition[];
  toToolDefinitions(
    format: ToolSchemaFormat,
  ): McpToolDefinition[] | OpenAiToolDefinition[] | AnthropicToolDefinition[];
  toToolDefinitions(
    format: ToolSchemaFormat = 'mcp',
  ): McpToolDefinition[] | OpenAiToolDefinition[] | AnthropicToolDefinition[] {
    const visible = TOOL_SPECS.filter((t) => {
      if (
        (t.name === 'policy_register_model' || t.name === 'policy_register_transition') &&
        this.policyConfig.rule_policy === 'locked' &&
        !this.policyConfig.advertise_locked_policy_tools
      ) {
        return false;
      }
      return true;
    });

    if (format === 'openai') {
      return visible.map((t) => ({
        type: 'function' as const,
        function: {
          name: t.name,
          description: t.description,
          parameters: t.inputSchema,
        },
      }));
    }
    if (format === 'anthropic') {
      return visible.map((t) => ({
        name: t.name,
        description: t.description,
        input_schema: t.inputSchema,
      }));
    }
    return visible.map((t) => ({
      name: t.name,
      description: t.description,
      inputSchema: t.inputSchema,
      annotations: t.annotations,
    }));
  }

  /** Return model/transition IDs sorted deterministically (used by `resources/list`). */
  registeredModelIds(): string[] {
    return [...this.models.keys()].sort(cmpLex);
  }

  registeredTransitionIds(): string[] {
    return [...this.transitions.keys()].sort(cmpLex);
  }

  /** Read-only resource accessor backing MCP `resources/read`. */
  readResource(uri: string): { mimeType: string; text: string } | null {
    if (uri === 'decl://audit/log') {
      const payload = cv.obj([
        ['chain_valid', cv.bool(this.verifyAuditChain())],
        ['records', cv.arr(this.audit.map(auditRecordToCoreValue))],
      ]);
      return { mimeType: 'application/json', text: coreValueToJson(payload) };
    }
    if (uri.startsWith('decl://models/')) {
      const rest = uri.slice('decl://models/'.length);
      const slash = rest.lastIndexOf('/');
      if (slash <= 0) return null;
      const id = decodeURIComponent(rest.slice(0, slash));
      const leaf = rest.slice(slash + 1);
      const entry = this.models.get(id);
      if (!entry) return null;
      if (leaf === 'summary') {
        const payload = cv.obj([
          ['model_id', cv.str(entry.id)],
          ['kind', cv.str(entry.kind)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['pinned', cv.bool(entry.pinned)],
          ['portable', cv.bool(entry.portable)],
          ['summary', modelSummaryToCoreValue(entry.summary)],
        ]);
        return { mimeType: 'application/json', text: coreValueToJson(payload) };
      }
      if (leaf === 'ir') {
        return { mimeType: 'application/json', text: serializeIr(entry.envelope) };
      }
      if (leaf === 'schema') {
        const js = toJsonSchema(entry.schema ?? entry.model, { lossPolicy: 'report' });
        return {
          mimeType: 'application/schema+json',
          text: coreValueToJson(jsArgToCoreValue(js.schema)),
        };
      }
      return null;
    }
    if (uri.startsWith('decl://transitions/')) {
      const rest = uri.slice('decl://transitions/'.length);
      const slash = rest.lastIndexOf('/');
      if (slash <= 0) return null;
      const id = decodeURIComponent(rest.slice(0, slash));
      const leaf = rest.slice(slash + 1);
      const entry = this.transitions.get(id);
      if (!entry) return null;
      if (leaf === 'summary') {
        const payload = cv.obj([
          ['transition_id', cv.str(entry.id)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['pinned', cv.bool(entry.pinned)],
          ['portable', cv.bool(entry.portable)],
          ['inspection', transitionInspectionToCoreValue(entry.envelope, entry.inspection)],
        ]);
        return { mimeType: 'application/json', text: coreValueToJson(payload) };
      }
      if (leaf === 'ir') {
        return { mimeType: 'application/json', text: serializeTransitionIr(entry.envelope) };
      }
      return null;
    }
    return null;
  }

  /** Execute a tool from plain JS arguments or `CoreValue`. */
  callTool(name: string, args: unknown = {}): AgentToolResult {
    const argsCore = jsArgToCoreValue(args ?? {});
    return this.callToolCore(name, argsCore);
  }

  /** Execute a tool with lossless `CoreValue` arguments (preserving `6.0` vs `6` and arbitrary-precision ints). */
  callToolCore(rawName: string, argsCore: CoreValue): AgentToolResult {
    const tool = normalizeToolName(rawName);
    const argsSha = sha256Hex([coreValueToJson(canonicalSortCoreValue(argsCore))]);

    const makeErrorResult = (
      toolLabel: string,
      code: ToolErrorCode,
      message: string,
      opts?: {
        targetId?: string;
        authCode?: AuthErrorCode;
        prevSha?: string;
        artifactSha?: string;
        ruleDelta?: RuleDelta;
        details?: [string, CoreValue][];
      },
    ): AgentToolResult => {
      const status: 'denied' | 'error' = opts?.authCode ? 'denied' : 'error';
      this.appendAudit({
        action: 'tool_call',
        tool: toolLabel,
        ...(opts?.targetId !== undefined ? { target_id: opts.targetId } : {}),
        status,
        ...(opts?.authCode !== undefined ? { auth_code: opts.authCode } : {}),
        ...(opts?.prevSha !== undefined ? { prev_artifact_sha256: opts.prevSha } : {}),
        ...(opts?.artifactSha !== undefined ? { artifact_sha256: opts.artifactSha } : {}),
        args_sha256: argsSha,
        result_ok: false,
        ...(opts?.ruleDelta !== undefined ? { rule_delta: opts.ruleDelta } : {}),
      });
      const errEntries: [string, CoreValue][] = [
        ['code', cv.str(code)],
        ['message', cv.str(message)],
        ...(opts?.ruleDelta
          ? [['rule_delta', ruleDeltaToCoreValue(opts.ruleDelta)] as [string, CoreValue]]
          : []),
        ...(opts?.details ?? []),
      ];
      const payload = cv.obj([
        ['ok', cv.bool(false)],
        ['error', cv.obj(errEntries)],
      ]);
      const content_json = coreValueToJson(payload);
      const { value } = coreValueToHostJson(payload);
      return {
        is_error: true,
        tool: toolLabel,
        content_core: payload,
        content_json,
        structured: value as Record<string, unknown>,
      };
    };

    const makeDomainResult = (
      canonTool: CanonicalToolName,
      payload: CoreValue,
      ok: boolean,
      opts?: {
        targetId?: string;
        prevSha?: string;
        artifactSha?: string;
        ruleDelta?: RuleDelta;
      },
    ): AgentToolResult => {
      this.appendAudit({
        action: 'tool_call',
        tool: canonTool,
        ...(opts?.targetId !== undefined ? { target_id: opts.targetId } : {}),
        status: 'allowed',
        ...(opts?.prevSha !== undefined ? { prev_artifact_sha256: opts.prevSha } : {}),
        ...(opts?.artifactSha !== undefined ? { artifact_sha256: opts.artifactSha } : {}),
        args_sha256: argsSha,
        result_ok: ok,
        ...(opts?.ruleDelta !== undefined ? { rule_delta: opts.ruleDelta } : {}),
      });
      const content_json = coreValueToJson(payload);
      const { value } = coreValueToHostJson(payload);
      return {
        is_error: false,
        tool: canonTool,
        content_core: payload,
        content_json,
        structured: value as Record<string, unknown>,
      };
    };

    if (!tool) {
      return makeErrorResult(rawName, 'TOOL_NOT_FOUND', `unknown tool: ${rawName}`);
    }
    if (argsCore.k !== 'object') {
      return makeErrorResult(tool, 'INVALID_ARGUMENTS', 'tool arguments must be a JSON object');
    }

    const argsMap = coreObjToMap(argsCore);
    const maybeModelId = argsMap.get('model_id');
    const maybeTrId = argsMap.get('transition_id');
    const targetId =
      maybeModelId?.k === 'string'
        ? maybeModelId.v
        : maybeTrId?.k === 'string'
          ? maybeTrId.v
          : undefined;

    const secretCheck = checkSecretPolicy(argsCore, this.policyConfig.secret_policy);
    if (!secretCheck.ok) {
      return makeErrorResult(tool, 'AUTH_SECRET_PATH_DENIED', secretCheck.message, {
        targetId,
        authCode: 'AUTH_SECRET_PATH_DENIED',
      });
    }

    const hasRuntimeInputs =
      argsMap.has('inputs') ||
      argsMap.has('input_json') ||
      argsMap.has('value') ||
      argsMap.has('value_json');
    const isDataTool =
      tool === 'model_validate' ||
      tool === 'model_evaluate' ||
      tool === 'model_explain' ||
      tool === 'transition_check' ||
      tool === 'transition_apply' ||
      (tool === 'model_impact' && hasRuntimeInputs);

    if (isDataTool && this.policyConfig.data_policy === 'inspect_only') {
      return makeErrorResult(
        tool,
        'AUTH_DATA_DENIED',
        `tool '${tool}' with data execution is denied under data_policy='inspect_only'`,
        { targetId, authCode: 'AUTH_DATA_DENIED' },
      );
    }

    switch (tool) {
      case 'registry_list': {
        const modelItems = this.registeredModelIds().map((id) => {
          const m = this.models.get(id)!;
          const entries: [string, CoreValue][] = [
            ['id', cv.str(m.id)],
            ['kind', cv.str(m.kind)],
            ['contract_sha256', cv.str(m.contract_sha256)],
            ['pinned', cv.bool(m.pinned)],
            ['portable', cv.bool(m.portable)],
          ];
          if (m.source !== undefined) entries.push(['source', cv.str(m.source)]);
          return cv.obj(entries);
        });
        const trItems = this.registeredTransitionIds().map((id) => {
          const t = this.transitions.get(id)!;
          const entries: [string, CoreValue][] = [
            ['id', cv.str(t.id)],
            ['contract_sha256', cv.str(t.contract_sha256)],
            ['pinned', cv.bool(t.pinned)],
            ['portable', cv.bool(t.portable)],
          ];
          if (t.source !== undefined) entries.push(['source', cv.str(t.source)]);
          return cv.obj(entries);
        });
        return makeDomainResult(
          tool,
          cv.obj([
            ['ok', cv.bool(true)],
            ['models', cv.arr(modelItems)],
            ['transitions', cv.arr(trItems)],
          ]),
          true,
        );
      }

      case 'model_describe': {
        const entry = this.requireModelEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const incJsVal = argsMap.get('include_json_schema');
        const incDepsVal = argsMap.get('include_dependencies');
        const lossPolVal = argsMap.get('loss_policy');
        const includeJsonSchema = incJsVal?.k === 'bool' ? incJsVal.v : false;
        const includeDeps = incDepsVal?.k === 'bool' ? incDepsVal.v : true;

        let lossPolicy: LossPolicy = 'report';
        if (lossPolVal !== undefined) {
          if (lossPolVal.k !== 'string') {
            return makeErrorResult(tool, 'INVALID_ARGUMENTS', 'loss_policy must be a string', {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const lp = lossPolVal.v;
          if (lp === 'annotate' || lp === 'report') lossPolicy = 'report';
          else if (lp === 'reject' || lp === 'strict') lossPolicy = 'strict';
          else if (lp === 'strip' || lp === 'embed') lossPolicy = 'embed';
          else {
            return makeErrorResult(tool, 'INVALID_ARGUMENTS', `invalid loss_policy '${lp}'`, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
        }

        const outEntries: [string, CoreValue][] = [
          ['ok', cv.bool(true)],
          ['model_id', cv.str(entry.id)],
          ['kind', cv.str(entry.kind)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['pinned', cv.bool(entry.pinned)],
          ['portable', cv.bool(entry.portable)],
          ['summary', modelSummaryToCoreValue(entry.summary)],
        ];
        if (includeDeps) {
          const graph = entry.schema ? entry.schema.dependencies() : entry.model.dependencies();
          outEntries.push(['dependency_overview', buildStaticOverview(graph)]);
        }
        if (includeJsonSchema) {
          try {
            const jsRes = toJsonSchema(entry.schema ?? entry.model, { lossPolicy });
            outEntries.push(['json_schema', jsArgToCoreValue(jsRes.schema)]);
            outEntries.push([
              'loss_report',
              cv.obj([
                ['fidelity', cv.str(jsRes.fidelity)],
                [
                  'losses',
                  cv.arr(
                    jsRes.losses.map((l) =>
                      cv.obj([
                        ['kind', cv.str(l.kind)],
                        ['path', cv.str(l.path)],
                        ['construct', cv.str(l.construct)],
                        ['boundary', cv.str(l.boundary)],
                        ['impact', cv.str(l.impact)],
                        ['detail', cv.str(l.detail)],
                      ]),
                    ),
                  ),
                ],
              ]),
            ]);
          } catch (err: any) {
            return makeErrorResult(
              tool,
              'INVALID_ARGUMENTS',
              err?.message ?? 'JSON Schema export failed under strict loss policy',
              { targetId: entry.id, artifactSha: entry.contract_sha256 },
            );
          }
        }
        return makeDomainResult(tool, cv.obj(outEntries), true, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'model_validate': {
        const entry = this.requireModelEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const boundInputs = this.extractCoreInputs(argsMap, entry);
        if ('errorCode' in boundInputs) {
          return makeErrorResult(tool, boundInputs.errorCode, boundInputs.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        const failOnWarnVal = argsMap.get('fail_on_warn');
        const failOnWarn = failOnWarnVal?.k === 'bool' ? failOnWarnVal.v : false;

        const res = entry.model.validate(boundInputs.inputs);
        const strip = entry.kind === 'schema' ? '__value' : undefined;
        const diags = res.diagnostics.map((d) => {
          const ad = coreDiagToAgentDiag({
            ...d,
            path: normalizeTracePath(d.path, strip),
          });
          return ad;
        });
        const errorCount = diags.filter((d) => d.severity === 'error').length;
        const warningCount = diags.filter((d) => d.severity === 'warn').length;
        const ok = errorCount === 0 && (!failOnWarn || warningCount === 0);

        const payload = cv.obj([
          ['ok', cv.bool(ok)],
          ['model_id', cv.str(entry.id)],
          ['kind', cv.str(entry.kind)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['portable', cv.bool(res.portable)],
          ['fail_on_warn', cv.bool(failOnWarn)],
          ['error_count', cv.int(errorCount)],
          ['warning_count', cv.int(warningCount)],
          ['diagnostics', cv.arr(diags.map(agentDiagToCoreValue))],
        ]);
        return makeDomainResult(tool, payload, ok, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'model_evaluate': {
        const entry = this.requireModelEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const boundInputs = this.extractCoreInputs(argsMap, entry);
        if ('errorCode' in boundInputs) {
          return makeErrorResult(tool, boundInputs.errorCode, boundInputs.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        const outputsArg = argsMap.get('outputs');
        let requestedOutputs: string[] | undefined;
        if (outputsArg !== undefined) {
          if (outputsArg.k !== 'array' || outputsArg.items.some((x) => x.k !== 'string')) {
            return makeErrorResult(
              tool,
              'INVALID_ARGUMENTS',
              'outputs must be an array of strings',
              { targetId: entry.id, artifactSha: entry.contract_sha256 },
            );
          }
          requestedOutputs = outputsArg.items.map(
            (x) => (x as Extract<CoreValue, { k: 'string' }>).v,
          );
        } else if (entry.kind === 'schema') {
          requestedOutputs = ['__value'];
        }

        const evalRes = entry.model.evaluate({
          inputs: boundInputs.inputs,
          ...(requestedOutputs ? { outputs: requestedOutputs } : {}),
        });
        const strip = entry.kind === 'schema' ? '__value' : undefined;
        const diags = evalRes.diagnostics.map((d) =>
          coreDiagToAgentDiag({ ...d, path: normalizeTracePath(d.path, strip) }),
        );

        const redactedPathsSet = new Set<string>();
        const outputsJsonEntries: [string, CoreValue][] = [];
        const outputsEntries: [string, CoreValue][] = [];
        let intPrecisionLoss = false;
        const outputKeys = Object.keys(evalRes.outputsValue).sort(cmpLex);
        for (const outName of outputKeys) {
          const outKey = entry.kind === 'schema' && outName === '__value' ? '$' : outName;
          const scrubbed = redactCoreValue(
            evalRes.outputsValue[outName],
            [outName === '__value' ? '$' : outName],
            this.policyConfig.secret_policy.redact_paths,
            redactedPathsSet,
          );
          const jsonText =
            redactedPathsSet.size > 0
              ? coreValueToJson(scrubbed)
              : (evalRes.outputsJson[outName] ?? coreValueToJson(scrubbed));
          outputsJsonEntries.push([outKey, cv.str(jsonText)]);
          outputsEntries.push([outKey, scrubbed]);
          const hostCheck = coreValueToHostJson(scrubbed);
          if (hostCheck.intPrecisionLoss) intPrecisionLoss = true;
        }
        const redactedPaths = [...redactedPathsSet].sort(cmpLex);

        const outPayloadEntries: [string, CoreValue][] = [
          ['ok', cv.bool(evalRes.ok)],
          ['model_id', cv.str(entry.id)],
          ['kind', cv.str(entry.kind)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['portable', cv.bool(evalRes.portable)],
          ['int_precision_loss', cv.bool(intPrecisionLoss)],
          ['outputs_json', cv.obj(outputsJsonEntries)],
          ['outputs', cv.obj(outputsEntries)],
        ];
        if (redactedPaths.length > 0) {
          outPayloadEntries.push(['redacted_paths', cv.arr(redactedPaths.map(cv.str))]);
        }
        outPayloadEntries.push(['diagnostics', cv.arr(diags.map(agentDiagToCoreValue))]);
        return makeDomainResult(tool, cv.obj(outPayloadEntries), evalRes.ok, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'model_explain': {
        const entry = this.requireModelEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const boundInputs = this.extractCoreInputs(argsMap, entry);
        if ('errorCode' in boundInputs) {
          return makeErrorResult(tool, boundInputs.errorCode, boundInputs.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        const targetPathVal = argsMap.get('target_path');
        const diagIdVal = argsMap.get('diagnostic_id');
        const maxDepthVal = argsMap.get('max_depth');
        const targetPathFilter =
          targetPathVal?.k === 'string'
            ? normalizeCandidateRuntimePath(targetPathVal.v, entry)
            : undefined;
        const diagIdFilter = diagIdVal?.k === 'string' ? diagIdVal.v : undefined;
        const maxDepth = maxDepthVal?.k === 'int' ? Math.max(1, Number(maxDepthVal.v)) : 8;

        const strip = entry.kind === 'schema' ? '__value' : undefined;
        const valRes = entry.model.validate(boundInputs.inputs);
        const trace = entry.model.traceDependencies(
          boundInputs.inputs,
          strip ? { stripRoot: strip, outputs: [strip] } : undefined,
        );
        const staticGraph = entry.schema ? entry.schema.dependencies() : entry.model.dependencies();

        const explanation = this.buildExplainPayload(
          entry,
          valRes.diagnostics,
          trace,
          staticGraph,
          strip,
          targetPathFilter,
          diagIdFilter,
          maxDepth,
        );
        const ok = valRes.ok;
        const payload = cv.obj([
          ['ok', cv.bool(ok)],
          ['model_id', cv.str(entry.id)],
          ['kind', cv.str(entry.kind)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['portable', cv.bool(valRes.portable)],
          ['diagnostics', explanation.diagnosticsCv],
          ['violations', explanation.violationsCv],
          ['editable_inputs', explanation.editableInputsCv],
          ['non_editable_slots', explanation.nonEditableSlotsCv],
        ]);
        return makeDomainResult(tool, payload, ok, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'model_impact': {
        const entry = this.requireModelEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const changedArg = argsMap.get('changed_paths');
        const symbolArg = argsMap.get('symbol_ids');
        const transArg = argsMap.get('transitive');
        const transitive = transArg?.k === 'bool' ? transArg.v : true;

        const changedPaths: string[] = [];
        if (changedArg !== undefined) {
          if (changedArg.k !== 'array' || changedArg.items.some((x) => x.k !== 'string')) {
            return makeErrorResult(
              tool,
              'INVALID_ARGUMENTS',
              'changed_paths must be an array of strings',
              { targetId: entry.id, artifactSha: entry.contract_sha256 },
            );
          }
          for (const it of changedArg.items) {
            changedPaths.push((it as Extract<CoreValue, { k: 'string' }>).v);
          }
        }
        const symbolIds: string[] = [];
        if (symbolArg !== undefined) {
          if (symbolArg.k !== 'array' || symbolArg.items.some((x) => x.k !== 'string')) {
            return makeErrorResult(
              tool,
              'INVALID_ARGUMENTS',
              'symbol_ids must be an array of strings',
              { targetId: entry.id, artifactSha: entry.contract_sha256 },
            );
          }
          for (const it of symbolArg.items) {
            symbolIds.push((it as Extract<CoreValue, { k: 'string' }>).v);
          }
        }

        const staticGraph = entry.schema ? entry.schema.dependencies() : entry.model.dependencies();
        const mode: 'static' | 'runtime' = hasRuntimeInputs ? 'runtime' : 'static';
        let trace: RuntimeDependencyTrace | undefined;
        if (hasRuntimeInputs) {
          const boundInputs = this.extractCoreInputs(argsMap, entry);
          if ('errorCode' in boundInputs) {
            return makeErrorResult(tool, boundInputs.errorCode, boundInputs.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const strip = entry.kind === 'schema' ? '__value' : undefined;
          trace = entry.model.traceDependencies(
            boundInputs.inputs,
            strip ? { stripRoot: strip, outputs: [strip] } : undefined,
          );
        }

        const impactCv = this.buildImpactPayload(
          entry,
          mode,
          staticGraph,
          trace,
          changedPaths,
          symbolIds,
          transitive,
        );
        return makeDomainResult(tool, impactCv, true, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'transition_describe': {
        const entry = this.requireTransitionEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const payload = cv.obj([
          ['ok', cv.bool(true)],
          ['transition_id', cv.str(entry.id)],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['pinned', cv.bool(entry.pinned)],
          ['portable', cv.bool(entry.portable)],
          ['inspection', transitionInspectionToCoreValue(entry.envelope, entry.inspection)],
        ]);
        return makeDomainResult(tool, payload, true, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'transition_check': {
        const entry = this.requireTransitionEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const opVal = argsMap.get('operation');
        const op = opVal === undefined ? 'check' : opVal.k === 'string' ? opVal.v : '';
        if (!['check', 'invariants', 'trace', 'merge'].includes(op)) {
          return makeErrorResult(
            tool,
            'INVALID_ARGUMENTS',
            "operation must be 'check' | 'invariants' | 'trace' | 'merge'",
            { targetId: entry.id, artifactSha: entry.contract_sha256 },
          );
        }
        const trVal = argsMap.get('transition');
        const trName = trVal?.k === 'string' ? trVal.v : undefined;
        const incVal = argsMap.get('incremental');
        const incremental = incVal?.k === 'bool' ? incVal.v : true;
        const detVal = argsMap.get('enforce_deterministic_match');
        const enforceDeterministicMatch = detVal?.k === 'bool' ? detVal.v : true;

        if (op === 'invariants') {
          const before = this.extractStateOrEventCore(argsMap, 'before', 'before_json');
          const after = this.extractStateOrEventCore(argsMap, 'after', 'after_json');
          if ('errorCode' in before) {
            return makeErrorResult(tool, before.errorCode, before.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          if ('errorCode' in after) {
            return makeErrorResult(tool, after.errorCode, after.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const res = entry.compiled.checkInvariants(before.value, after.value, { incremental });
          const outEntries: [string, CoreValue][] = [
            ['ok', cv.bool(res.ok)],
            ['transition_id', cv.str(entry.id)],
            ['operation', cv.str('invariants')],
            ['contract_sha256', cv.str(entry.contract_sha256)],
            ['portable', cv.bool(res.portable)],
          ];
          if (res.before_hash !== undefined)
            outEntries.push(['before_hash', cv.str(res.before_hash)]);
          if (res.after_hash !== undefined) outEntries.push(['after_hash', cv.str(res.after_hash)]);
          if (res.stuttering !== undefined)
            outEntries.push(['stuttering', cv.bool(res.stuttering)]);
          if (res.diff !== undefined) outEntries.push(['diff', stateDiffToCoreValue(res.diff)]);
          outEntries.push(['issues', cv.arr(res.issues.map(transitionIssueToCoreValue))]);
          return makeDomainResult(tool, cv.obj(outEntries), res.ok, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }

        if (op === 'trace') {
          const statesList = this.extractStatesArray(argsMap);
          if ('errorCode' in statesList) {
            return makeErrorResult(tool, statesList.errorCode, statesList.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const stepsArg = argsMap.get('steps');
          if (!stepsArg || stepsArg.k !== 'array') {
            return makeErrorResult(tool, 'INVALID_ARGUMENTS', 'trace requires steps array', {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const steps = this.decodeTraceSteps(stepsArg.items);
          if ('errorCode' in steps) {
            return makeErrorResult(tool, steps.errorCode, steps.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const res = entry.compiled.checkTrace(statesList.states, steps.steps, {
            incremental,
            enforceDeterministicMatch,
          });
          const outEntries: [string, CoreValue][] = [
            ['ok', cv.bool(res.ok)],
            ['transition_id', cv.str(entry.id)],
            ['operation', cv.str('trace')],
            ['contract_sha256', cv.str(entry.contract_sha256)],
            ['portable', cv.bool(entry.portable)],
          ];
          if (res.final_hash !== undefined) outEntries.push(['final_hash', cv.str(res.final_hash)]);
          outEntries.push(['hashes', cv.arr(res.hashes.map(cv.str))]);
          outEntries.push(['steps', this.encodeTraceSteps(res.steps)]);
          outEntries.push(['issues', cv.arr(res.issues.map(transitionIssueToCoreValue))]);
          return makeDomainResult(tool, cv.obj(outEntries), res.ok, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }

        if (op === 'merge') {
          const base = this.extractStateOrEventCore(argsMap, 'base', 'base_json');
          const left = this.extractStateOrEventCore(argsMap, 'left', 'left_json');
          const right = this.extractStateOrEventCore(argsMap, 'right', 'right_json');
          if ('errorCode' in base) {
            return makeErrorResult(tool, base.errorCode, base.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          if ('errorCode' in left) {
            return makeErrorResult(tool, left.errorCode, left.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          if ('errorCode' in right) {
            return makeErrorResult(tool, right.errorCode, right.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const polVal = argsMap.get('policy');
          const rawPolicy = polVal?.k === 'string' ? polVal.v : 'disjoint_entity_merge';
          let mergePolicy: MergePolicy;
          if (rawPolicy === 'fail_on_conflict' || rawPolicy === 'optimistic_serialize') {
            mergePolicy = 'optimistic_serialize';
          } else if (
            rawPolicy === 'disjoint_entity_merge' ||
            rawPolicy === 'custom_domain_resolver'
          ) {
            mergePolicy = rawPolicy;
          } else {
            return makeErrorResult(
              tool,
              'INVALID_ARGUMENTS',
              `invalid merge policy: ${rawPolicy}`,
              { targetId: entry.id, artifactSha: entry.contract_sha256 },
            );
          }

          const res = entry.compiled.checkConcurrentMerge(base.value, left.value, right.value, {
            policy: mergePolicy,
            incremental,
          });
          const outEntries: [string, CoreValue][] = [
            ['ok', cv.bool(res.ok)],
            ['transition_id', cv.str(entry.id)],
            ['operation', cv.str('merge')],
            ['contract_sha256', cv.str(entry.contract_sha256)],
            ['portable', cv.bool(entry.portable)],
            ['policy', cv.str(res.policy)],
          ];
          if (res.merged_hash !== undefined)
            outEntries.push(['merged_hash', cv.str(res.merged_hash)]);
          if (res.merged_state !== undefined) {
            const canonCore = entry.compiled.toCanonicalStateCoreValue(res.merged_state);
            outEntries.push(['merged_state_json', cv.str(coreValueToJson(canonCore))]);
            outEntries.push(['merged_state', canonCore]);
          }
          outEntries.push([
            'conflicts',
            cv.arr(
              res.conflicts.map((c) => {
                const cEntries: [string, CoreValue][] = [['kind', cv.str(c.kind)]];
                if (c.entity_type !== undefined)
                  cEntries.push(['entity_type', cv.str(c.entity_type)]);
                if (c.key !== undefined) cEntries.push(['key', cv.str(c.key)]);
                if (c.field !== undefined) cEntries.push(['field', cv.str(c.field)]);
                cEntries.push(['path', cv.str(c.path)]);
                cEntries.push(['decl_path', cv.str(c.decl_path)]);
                if (c.base !== undefined) cEntries.push(['base', jsArgToCoreValue(c.base)]);
                if (c.left !== undefined) cEntries.push(['left', jsArgToCoreValue(c.left)]);
                if (c.right !== undefined) cEntries.push(['right', jsArgToCoreValue(c.right)]);
                cEntries.push(['message', cv.str(c.message)]);
                return cv.obj(cEntries);
              }),
            ),
          ]);
          outEntries.push(['issues', cv.arr(res.issues.map(transitionIssueToCoreValue))]);
          return makeDomainResult(tool, cv.obj(outEntries), res.ok, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }

        // Default operation === 'check'
        const before = this.extractStateOrEventCore(argsMap, 'before', 'before_json');
        const event = this.extractStateOrEventCore(argsMap, 'event', 'event_json', true);
        const after = this.extractStateOrEventCore(argsMap, 'after', 'after_json');
        if ('errorCode' in before) {
          return makeErrorResult(tool, before.errorCode, before.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        if ('errorCode' in event) {
          return makeErrorResult(tool, event.errorCode, event.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        if ('errorCode' in after) {
          return makeErrorResult(tool, after.errorCode, after.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        const res = entry.compiled.check(before.value, event.value ?? cv.obj([]), after.value, {
          ...(trName !== undefined ? { transition: trName } : {}),
          incremental,
          enforceDeterministicMatch,
        });
        const outEntries: [string, CoreValue][] = [
          ['ok', cv.bool(res.ok)],
          ['transition_id', cv.str(entry.id)],
          ['operation', cv.str('check')],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['portable', cv.bool(res.portable)],
        ];
        if (res.transition !== undefined) outEntries.push(['transition', cv.str(res.transition)]);
        if (res.before_hash !== undefined)
          outEntries.push(['before_hash', cv.str(res.before_hash)]);
        if (res.after_hash !== undefined) outEntries.push(['after_hash', cv.str(res.after_hash)]);
        if (res.stuttering !== undefined) outEntries.push(['stuttering', cv.bool(res.stuttering)]);
        if (res.diff !== undefined) outEntries.push(['diff', stateDiffToCoreValue(res.diff)]);
        outEntries.push(['issues', cv.arr(res.issues.map(transitionIssueToCoreValue))]);
        return makeDomainResult(tool, cv.obj(outEntries), res.ok, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'transition_apply': {
        const entry = this.requireTransitionEntry(argsMap, tool, makeErrorResult);
        if (!('id' in entry)) return entry;
        const opVal = argsMap.get('operation');
        const op = opVal === undefined ? 'apply' : opVal.k === 'string' ? opVal.v : '';
        if (op !== 'apply' && op !== 'simulate_trace') {
          return makeErrorResult(
            tool,
            'INVALID_ARGUMENTS',
            "operation must be 'apply' | 'simulate_trace'",
            {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            },
          );
        }
        const before = this.extractStateOrEventCore(argsMap, 'before', 'before_json');
        if ('errorCode' in before) {
          return makeErrorResult(tool, before.errorCode, before.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        const incVal = argsMap.get('incremental');
        const incremental = incVal?.k === 'bool' ? incVal.v : true;

        if (op === 'simulate_trace') {
          const stepsArg = argsMap.get('steps');
          if (!stepsArg || stepsArg.k !== 'array') {
            return makeErrorResult(
              tool,
              'INVALID_ARGUMENTS',
              'simulate_trace requires steps array',
              {
                targetId: entry.id,
                artifactSha: entry.contract_sha256,
              },
            );
          }
          const steps = this.decodeTraceSteps(stepsArg.items);
          if ('errorCode' in steps) {
            return makeErrorResult(tool, steps.errorCode, steps.message, {
              targetId: entry.id,
              artifactSha: entry.contract_sha256,
            });
          }
          const stopVal = argsMap.get('stop_on_error');
          const stopOnError = stopVal?.k === 'bool' ? stopVal.v : true;
          const maxStepsVal = argsMap.get('max_steps');
          const maxSteps = maxStepsVal?.k === 'int' ? Number(maxStepsVal.v) : undefined;
          const res = entry.compiled.simulateTrace(before.value, steps.steps, {
            incremental,
            stopOnError,
            ...(maxSteps !== undefined ? { maxSteps } : {}),
          });
          const redactedSet = new Set<string>();
          let intLoss = false;
          const outEntries: [string, CoreValue][] = [
            ['ok', cv.bool(res.ok)],
            ['transition_id', cv.str(entry.id)],
            ['operation', cv.str('simulate_trace')],
            ['contract_sha256', cv.str(entry.contract_sha256)],
            ['portable', cv.bool(entry.portable)],
          ];
          let finalStateCv: CoreValue | undefined;
          if (res.final_state !== undefined) {
            const rawCanon = entry.compiled.toCanonicalStateCoreValue(res.final_state);
            finalStateCv = redactCoreValue(
              rawCanon,
              ['$'],
              this.policyConfig.secret_policy.redact_paths,
              redactedSet,
            );
            if (coreValueToHostJson(finalStateCv).intPrecisionLoss) intLoss = true;
          }
          outEntries.push(['int_precision_loss', cv.bool(intLoss)]);
          if (res.final_hash !== undefined) outEntries.push(['final_hash', cv.str(res.final_hash)]);
          if (finalStateCv !== undefined) {
            outEntries.push(['final_state_json', cv.str(coreValueToJson(finalStateCv))]);
            outEntries.push(['final_state', finalStateCv]);
          }
          outEntries.push(['hashes', cv.arr(res.hashes.map(cv.str))]);
          outEntries.push(['steps', this.encodeTraceSteps(res.steps)]);
          const redactedPaths = [...redactedSet].sort(cmpLex);
          if (redactedPaths.length > 0) {
            outEntries.push(['redacted_paths', cv.arr(redactedPaths.map(cv.str))]);
          }
          outEntries.push(['issues', cv.arr(res.issues.map(transitionIssueToCoreValue))]);
          return makeDomainResult(tool, cv.obj(outEntries), res.ok, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }

        const event = this.extractStateOrEventCore(argsMap, 'event', 'event_json', true);
        if ('errorCode' in event) {
          return makeErrorResult(tool, event.errorCode, event.message, {
            targetId: entry.id,
            artifactSha: entry.contract_sha256,
          });
        }
        const trVal = argsMap.get('transition');
        const trName = trVal?.k === 'string' ? trVal.v : undefined;
        const res = entry.compiled.apply(before.value, event.value ?? cv.obj([]), {
          ...(trName !== undefined ? { transition: trName } : {}),
          incremental,
        });
        const redactedSet = new Set<string>();
        let intLoss = false;
        let afterStateCv: CoreValue | undefined;
        if (res.afterState !== undefined) {
          const rawCanon = entry.compiled.toCanonicalStateCoreValue(res.afterState);
          afterStateCv = redactCoreValue(
            rawCanon,
            ['$'],
            this.policyConfig.secret_policy.redact_paths,
            redactedSet,
          );
          if (coreValueToHostJson(afterStateCv).intPrecisionLoss) intLoss = true;
        }
        const redactedPaths = [...redactedSet].sort(cmpLex);
        const outEntries: [string, CoreValue][] = [
          ['ok', cv.bool(res.ok)],
          ['transition_id', cv.str(entry.id)],
          ['operation', cv.str('apply')],
          ['contract_sha256', cv.str(entry.contract_sha256)],
          ['portable', cv.bool(res.portable)],
          ['int_precision_loss', cv.bool(intLoss)],
        ];
        if (res.transition !== undefined) outEntries.push(['transition', cv.str(res.transition)]);
        if (res.before_hash !== undefined)
          outEntries.push(['before_hash', cv.str(res.before_hash)]);
        if (res.after_hash !== undefined) outEntries.push(['after_hash', cv.str(res.after_hash)]);
        if (res.stuttering !== undefined) outEntries.push(['stuttering', cv.bool(res.stuttering)]);
        if (afterStateCv !== undefined) {
          outEntries.push(['after_state_json', cv.str(coreValueToJson(afterStateCv))]);
          outEntries.push(['after_state', afterStateCv]);
        }
        if (res.diff !== undefined) outEntries.push(['diff', stateDiffToCoreValue(res.diff)]);
        if (redactedPaths.length > 0) {
          outEntries.push(['redacted_paths', cv.arr(redactedPaths.map(cv.str))]);
        }
        outEntries.push(['issues', cv.arr(res.issues.map(transitionIssueToCoreValue))]);
        return makeDomainResult(tool, cv.obj(outEntries), res.ok, {
          targetId: entry.id,
          artifactSha: entry.contract_sha256,
        });
      }

      case 'policy_register_model': {
        const modelIdVal = argsMap.get('model_id');
        const irJsonVal = argsMap.get('model_ir_json');
        if (modelIdVal?.k !== 'string' || !modelIdVal.v || irJsonVal?.k !== 'string') {
          return makeErrorResult(
            tool,
            'INVALID_ARGUMENTS',
            'policy_register_model requires string model_id and model_ir_json',
          );
        }
        const id = modelIdVal.v;
        const prev = this.models.get(id);
        if (this.policyConfig.rule_policy === 'locked') {
          return makeErrorResult(
            tool,
            'AUTH_RULE_LOCKED',
            "rule registration is forbidden when rule_policy='locked'",
            { targetId: id, authCode: 'AUTH_RULE_LOCKED', prevSha: prev?.contract_sha256 },
          );
        }
        if (prev && (this.policyConfig.rule_policy === 'append_only' || prev.pinned)) {
          return makeErrorResult(
            tool,
            'AUTH_RULE_PINNED',
            `model '${id}' is pinned and cannot be replaced under current rule_policy`,
            { targetId: id, authCode: 'AUTH_RULE_PINNED', prevSha: prev.contract_sha256 },
          );
        }

        const parsed = parseIr(irJsonVal.v, `<policy:${id}>`);
        if (!parsed.ok || !parsed.envelope) {
          return makeErrorResult(
            tool,
            'COMPILE_ERROR',
            parsed.diagnostics[0]?.message ?? 'invalid model_ir_json',
            { targetId: id, prevSha: prev?.contract_sha256 },
          );
        }
        const candEnv = parsed.envelope;
        const exts = collectIrExtensions(candEnv);
        const extCheck = checkExtensionPolicy(exts, this.policyConfig.extension_policy);
        if (!extCheck.ok) {
          return makeErrorResult(tool, 'AUTH_EXTENSION_DENIED', extCheck.message, {
            targetId: id,
            authCode: 'AUTH_EXTENSION_DENIED',
            prevSha: prev?.contract_sha256,
          });
        }

        const canonJson = serializeIr(candEnv);
        const newSha = sha256Hex([canonJson]);
        const expectedShaVal = argsMap.get('expected_sha256');
        if (expectedShaVal !== undefined) {
          if (expectedShaVal.k !== 'string') {
            return makeErrorResult(tool, 'INVALID_ARGUMENTS', 'expected_sha256 must be a string', {
              targetId: id,
            });
          }
          if (expectedShaVal.v !== newSha) {
            return makeErrorResult(
              tool,
              'AUTH_HASH_MISMATCH',
              `expected_sha256 ${expectedShaVal.v} did not match compiled digest ${newSha}`,
              {
                targetId: id,
                authCode: 'AUTH_HASH_MISMATCH',
                prevSha: prev?.contract_sha256,
                artifactSha: newSha,
              },
            );
          }
        }

        const compRes = compileModel(candEnv, {
          allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
        });
        if (!compRes.ok || !compRes.model) {
          return makeErrorResult(
            tool,
            'COMPILE_ERROR',
            compRes.diagnostics[0]?.message ?? 'model compilation failed',
            { targetId: id, prevSha: prev?.contract_sha256 },
          );
        }

        let ruleDelta: RuleDelta | undefined;
        if (prev) {
          ruleDelta = computeModelRuleDelta(prev.envelope, candEnv);
          if (this.policyConfig.forbid_rule_weakening && ruleDelta.rule_weakened) {
            return makeErrorResult(
              tool,
              'AUTH_RULE_WEAKENED',
              `model update for '${id}' weakens validation rules and was rejected`,
              {
                targetId: id,
                authCode: 'AUTH_RULE_WEAKENED',
                prevSha: prev.contract_sha256,
                artifactSha: newSha,
                ruleDelta,
              },
            );
          }
        }

        const pinnedVal = argsMap.get('pinned');
        const nextPinned = pinnedVal?.k === 'bool' ? pinnedVal.v : false;
        const summary = compRes.model.inspect();
        this.models.set(id, {
          id,
          kind: 'model',
          envelope: candEnv,
          model: compRes.model,
          contract_sha256: newSha,
          pinned: nextPinned,
          portable: summary.portable,
          summary,
          memberKinds: collectMemberKindIndex(summary),
          soleInputName: findSoleInputName(summary),
        });
        const outEntries: [string, CoreValue][] = [
          ['ok', cv.bool(true)],
          ['id', cv.str(id)],
          ['kind', cv.str('model')],
          ['replaced', cv.bool(Boolean(prev))],
          ['contract_sha256', cv.str(newSha)],
          ['pinned', cv.bool(nextPinned)],
          ['portable', cv.bool(summary.portable)],
        ];
        if (ruleDelta) outEntries.push(['rule_delta', ruleDeltaToCoreValue(ruleDelta)]);
        return makeDomainResult(tool, cv.obj(outEntries), true, {
          targetId: id,
          prevSha: prev?.contract_sha256,
          artifactSha: newSha,
          ruleDelta,
        });
      }

      case 'policy_register_transition': {
        const trIdVal = argsMap.get('transition_id');
        const trJsonVal = argsMap.get('transition_ir_json');
        if (trIdVal?.k !== 'string' || !trIdVal.v || trJsonVal?.k !== 'string') {
          return makeErrorResult(
            tool,
            'INVALID_ARGUMENTS',
            'policy_register_transition requires string transition_id and transition_ir_json',
          );
        }
        const id = trIdVal.v;
        const prev = this.transitions.get(id);
        if (this.policyConfig.rule_policy === 'locked') {
          return makeErrorResult(
            tool,
            'AUTH_RULE_LOCKED',
            "rule registration is forbidden when rule_policy='locked'",
            { targetId: id, authCode: 'AUTH_RULE_LOCKED', prevSha: prev?.contract_sha256 },
          );
        }
        if (prev && (this.policyConfig.rule_policy === 'append_only' || prev.pinned)) {
          return makeErrorResult(
            tool,
            'AUTH_RULE_PINNED',
            `transition '${id}' is pinned and cannot be replaced under current rule_policy`,
            { targetId: id, authCode: 'AUTH_RULE_PINNED', prevSha: prev.contract_sha256 },
          );
        }

        // First parse with allowExtensions to distinguish extension denials cleanly from syntax errors.
        const parsedRaw = parseTransitionIr(trJsonVal.v, {
          allowExtensions: this.policyConfig.extension_policy.allow_non_portable
            ? ['__probe__', ...this.policyConfig.extension_policy.allowed_extensions]
            : [],
        });
        let rawObj: TransitionIrEnvelope | undefined;
        try {
          rawObj = JSON.parse(trJsonVal.v) as TransitionIrEnvelope;
        } catch {
          rawObj = undefined;
        }
        if (rawObj && Array.isArray(rawObj.extensions)) {
          const allExts = collectIrExtensions({
            extensions: rawObj.extensions,
            state_model: rawObj.state_model ?? {
              ir_version: '1.0',
              entry: '',
              modules: [],
              extensions: [],
            },
            ...(rawObj.event_model ? { event_model: rawObj.event_model } : {}),
          } as TransitionIrEnvelope);
          const extCheck = checkExtensionPolicy(allExts, this.policyConfig.extension_policy);
          if (!extCheck.ok) {
            return makeErrorResult(tool, 'AUTH_EXTENSION_DENIED', extCheck.message, {
              targetId: id,
              authCode: 'AUTH_EXTENSION_DENIED',
              prevSha: prev?.contract_sha256,
            });
          }
        }
        const parsed = parseTransitionIr(trJsonVal.v, {
          allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
        });
        if (!parsed.ok || !parsed.envelope) {
          return makeErrorResult(
            tool,
            'COMPILE_ERROR',
            parsed.diagnostics[0]?.message ??
              parsedRaw.diagnostics[0]?.message ??
              'invalid transition_ir_json',
            { targetId: id, prevSha: prev?.contract_sha256 },
          );
        }
        const candEnv = parsed.envelope;
        const allExts = collectIrExtensions(candEnv);
        const extCheck = checkExtensionPolicy(allExts, this.policyConfig.extension_policy);
        if (!extCheck.ok) {
          return makeErrorResult(tool, 'AUTH_EXTENSION_DENIED', extCheck.message, {
            targetId: id,
            authCode: 'AUTH_EXTENSION_DENIED',
            prevSha: prev?.contract_sha256,
          });
        }

        const canonJson = serializeTransitionIr(candEnv);
        const newSha = sha256Hex([canonJson]);
        const expectedShaVal = argsMap.get('expected_sha256');
        if (expectedShaVal !== undefined) {
          if (expectedShaVal.k !== 'string') {
            return makeErrorResult(tool, 'INVALID_ARGUMENTS', 'expected_sha256 must be a string', {
              targetId: id,
            });
          }
          if (expectedShaVal.v !== newSha) {
            return makeErrorResult(
              tool,
              'AUTH_HASH_MISMATCH',
              `expected_sha256 ${expectedShaVal.v} did not match compiled digest ${newSha}`,
              {
                targetId: id,
                authCode: 'AUTH_HASH_MISMATCH',
                prevSha: prev?.contract_sha256,
                artifactSha: newSha,
              },
            );
          }
        }

        let compiled: CompiledTransition<any, any>;
        try {
          compiled = compileTransition(candEnv, {
            allowExtensions: this.policyConfig.extension_policy.allowed_extensions,
          });
        } catch (err: any) {
          return makeErrorResult(
            tool,
            'COMPILE_ERROR',
            err?.message ?? 'transition compilation failed',
            { targetId: id, prevSha: prev?.contract_sha256 },
          );
        }

        let ruleDelta: RuleDelta | undefined;
        if (prev) {
          ruleDelta = computeTransitionRuleDelta(prev.envelope, candEnv);
          if (this.policyConfig.forbid_rule_weakening && ruleDelta.rule_weakened) {
            return makeErrorResult(
              tool,
              'AUTH_RULE_WEAKENED',
              `transition update for '${id}' weakens validation/transition rules and was rejected`,
              {
                targetId: id,
                authCode: 'AUTH_RULE_WEAKENED',
                prevSha: prev.contract_sha256,
                artifactSha: newSha,
                ruleDelta,
              },
            );
          }
        }

        const pinnedVal = argsMap.get('pinned');
        const nextPinned = pinnedVal?.k === 'bool' ? pinnedVal.v : false;
        const portable = allExts.length === 0;
        this.transitions.set(id, {
          id,
          envelope: candEnv,
          compiled,
          contract_sha256: newSha,
          pinned: nextPinned,
          portable,
          inspection: compiled.inspect(),
        });
        const outEntries: [string, CoreValue][] = [
          ['ok', cv.bool(true)],
          ['id', cv.str(id)],
          ['kind', cv.str('transition')],
          ['replaced', cv.bool(Boolean(prev))],
          ['contract_sha256', cv.str(newSha)],
          ['pinned', cv.bool(nextPinned)],
          ['portable', cv.bool(portable)],
        ];
        if (ruleDelta) outEntries.push(['rule_delta', ruleDeltaToCoreValue(ruleDelta)]);
        return makeDomainResult(tool, cv.obj(outEntries), true, {
          targetId: id,
          prevSha: prev?.contract_sha256,
          artifactSha: newSha,
          ruleDelta,
        });
      }

      case 'audit_log': {
        const sinceVal = argsMap.get('since_seq');
        const limitVal = argsMap.get('limit');
        const sinceSeq = sinceVal?.k === 'int' ? Number(sinceVal.v) : 0;
        const limit = limitVal?.k === 'int' ? Number(limitVal.v) : undefined;
        if ((sinceVal !== undefined && sinceVal.k !== 'int') || sinceSeq < 0) {
          return makeErrorResult(
            tool,
            'INVALID_ARGUMENTS',
            'since_seq must be a non-negative integer',
          );
        }
        if (limitVal !== undefined && (limitVal.k !== 'int' || (limit ?? 0) < 1)) {
          return makeErrorResult(tool, 'INVALID_ARGUMENTS', 'limit must be a positive integer');
        }
        const filtered = this.audit.filter((r) => r.seq >= sinceSeq);
        const slice = limit !== undefined ? filtered.slice(0, limit) : filtered;
        const allowedCount = this.audit.filter((r) => r.status === 'allowed').length;
        const deniedCount = this.audit.filter((r) => r.status === 'denied').length;
        const errorCount = this.audit.filter((r) => r.status === 'error').length;
        const payload = cv.obj([
          ['ok', cv.bool(true)],
          ['chain_valid', cv.bool(this.verifyAuditChain())],
          ['total_count', cv.int(this.audit.length)],
          ['allowed_count', cv.int(allowedCount)],
          ['denied_count', cv.int(deniedCount)],
          ['error_count', cv.int(errorCount)],
          ['records', cv.arr(slice.map(auditRecordToCoreValue))],
        ]);
        return makeDomainResult(tool, payload, true);
      }
    }
  }

  // ---------------- argument decoding & graph analysis helpers ----------------

  private requireModelEntry(
    argsMap: Map<string, CoreValue>,
    tool: CanonicalToolName,
    makeErr: (
      toolLabel: string,
      code: ToolErrorCode,
      message: string,
      opts?: { targetId?: string; artifactSha?: string },
    ) => AgentToolResult,
  ): RegisteredModelEntry | AgentToolResult {
    const idVal = argsMap.get('model_id');
    if (idVal?.k !== 'string' || !idVal.v) {
      return makeErr(tool, 'INVALID_ARGUMENTS', 'model_id must be a non-empty string');
    }
    const entry = this.models.get(idVal.v);
    if (!entry) {
      return makeErr(tool, 'ARTIFACT_NOT_FOUND', `unknown model_id: ${idVal.v}`, {
        targetId: idVal.v,
      });
    }
    return entry;
  }

  private requireTransitionEntry(
    argsMap: Map<string, CoreValue>,
    tool: CanonicalToolName,
    makeErr: (
      toolLabel: string,
      code: ToolErrorCode,
      message: string,
      opts?: { targetId?: string; artifactSha?: string },
    ) => AgentToolResult,
  ): RegisteredTransitionEntry | AgentToolResult {
    const idVal = argsMap.get('transition_id');
    if (idVal?.k !== 'string' || !idVal.v) {
      return makeErr(tool, 'INVALID_ARGUMENTS', 'transition_id must be a non-empty string');
    }
    const entry = this.transitions.get(idVal.v);
    if (!entry) {
      return makeErr(tool, 'ARTIFACT_NOT_FOUND', `unknown transition_id: ${idVal.v}`, {
        targetId: idVal.v,
      });
    }
    return entry;
  }

  private extractCoreInputs(
    argsMap: Map<string, CoreValue>,
    entry: RegisteredModelEntry,
  ): { inputs: Record<string, CoreInput> } | { errorCode: ToolErrorCode; message: string } {
    const out: Record<string, CoreInput> = {};
    const inputsArg = argsMap.get('inputs');
    if (inputsArg !== undefined) {
      if (inputsArg.k !== 'object') {
        return { errorCode: 'INVALID_ARGUMENTS', message: 'inputs must be an object' };
      }
      for (const [k, v] of inputsArg.entries) {
        out[k] = { kind: 'value', value: v };
      }
    }
    const inputJsonArg = argsMap.get('input_json');
    if (inputJsonArg !== undefined) {
      if (inputJsonArg.k !== 'object') {
        return {
          errorCode: 'INVALID_ARGUMENTS',
          message: 'input_json must be an object of JSON strings',
        };
      }
      for (const [k, v] of inputJsonArg.entries) {
        if (v.k !== 'string') {
          return {
            errorCode: 'INVALID_ARGUMENTS',
            message: `input_json.${k} must be a JSON string`,
          };
        }
        out[k] = { kind: 'json', text: v.v };
      }
    }
    const valArg = argsMap.get('value');
    const valJsonArg = argsMap.get('value_json');
    if (valArg !== undefined || valJsonArg !== undefined) {
      if (valJsonArg !== undefined && valJsonArg.k !== 'string') {
        return { errorCode: 'INVALID_ARGUMENTS', message: 'value_json must be a JSON string' };
      }
      const targetKey = entry.kind === 'schema' ? '__value' : entry.soleInputName;
      if (!targetKey) {
        return {
          errorCode: 'INVALID_ARGUMENTS',
          message: `model '${entry.id}' does not have a single unique input; pass inputs/input_json map instead`,
        };
      }
      out[targetKey] =
        valJsonArg?.k === 'string'
          ? { kind: 'json', text: valJsonArg.v }
          : { kind: 'value', value: valArg! };
    }
    return { inputs: out };
  }

  private extractStateOrEventCore(
    argsMap: Map<string, CoreValue>,
    valKey: string,
    jsonKey: string,
    optional = false,
  ): { value: CoreValue | undefined } | { errorCode: ToolErrorCode; message: string } {
    const j = argsMap.get(jsonKey);
    if (j !== undefined) {
      if (j.k !== 'string') {
        return { errorCode: 'INVALID_ARGUMENTS', message: `${jsonKey} must be a JSON string` };
      }
      try {
        return { value: jsonToCoreValue(j.v) };
      } catch (err: any) {
        return {
          errorCode: 'INVALID_ARGUMENTS',
          message: `${jsonKey} is not valid JSON: ${err?.message ?? String(err)}`,
        };
      }
    }
    const v = argsMap.get(valKey);
    if (v !== undefined) return { value: v };
    if (optional) return { value: undefined };
    return {
      errorCode: 'INVALID_ARGUMENTS',
      message: `missing required argument ${valKey} or ${jsonKey}`,
    };
  }

  private extractStatesArray(
    argsMap: Map<string, CoreValue>,
  ): { states: CoreValue[] } | { errorCode: ToolErrorCode; message: string } {
    const sj = argsMap.get('states_json');
    if (sj !== undefined) {
      if (sj.k !== 'array' || sj.items.some((x) => x.k !== 'string')) {
        return {
          errorCode: 'INVALID_ARGUMENTS',
          message: 'states_json must be an array of JSON strings',
        };
      }
      const states: CoreValue[] = [];
      for (let i = 0; i < sj.items.length; i++) {
        const s = (sj.items[i] as Extract<CoreValue, { k: 'string' }>).v;
        try {
          states.push(jsonToCoreValue(s));
        } catch (err: any) {
          return {
            errorCode: 'INVALID_ARGUMENTS',
            message: `states_json[${i}] is invalid JSON: ${err?.message ?? String(err)}`,
          };
        }
      }
      return { states };
    }
    const sa = argsMap.get('states');
    if (sa?.k === 'array') return { states: sa.items };
    return {
      errorCode: 'INVALID_ARGUMENTS',
      message: 'trace requires states or states_json array',
    };
  }

  private decodeTraceSteps(
    items: CoreValue[],
  ): { steps: TraceStepInput<CoreValue>[] } | { errorCode: ToolErrorCode; message: string } {
    const steps: TraceStepInput<CoreValue>[] = [];
    for (let i = 0; i < items.length; i++) {
      const it = items[i];
      if (it.k !== 'object') {
        return { errorCode: 'INVALID_ARGUMENTS', message: `steps[${i}] must be a JSON object` };
      }
      const m = coreObjToMap(it);
      const evJson = m.get('event_json');
      const evVal = m.get('event');
      const trVal = m.get('transition');
      if (evJson !== undefined || evVal !== undefined || trVal !== undefined) {
        let evCore: CoreValue | undefined = evVal;
        if (evJson !== undefined) {
          if (evJson.k !== 'string') {
            return {
              errorCode: 'INVALID_ARGUMENTS',
              message: `steps[${i}].event_json must be a JSON string`,
            };
          }
          try {
            evCore = jsonToCoreValue(evJson.v);
          } catch (err: any) {
            return {
              errorCode: 'INVALID_ARGUMENTS',
              message: `steps[${i}].event_json is invalid JSON: ${err?.message ?? String(err)}`,
            };
          }
        }
        steps.push({
          ...(trVal?.k === 'string' ? { transition: trVal.v } : {}),
          event: evCore ?? cv.obj([]),
        });
      } else {
        steps.push(it);
      }
    }
    return { steps };
  }

  private encodeTraceSteps(steps: readonly any[]): CoreValue {
    return cv.arr(
      steps.map((s) => {
        const entries: [string, CoreValue][] = [
          ['index', cv.int(s.index)],
          ['ok', cv.bool(s.ok)],
        ];
        if (s.transition !== undefined) entries.push(['transition', cv.str(s.transition)]);
        if (s.before_hash !== undefined) entries.push(['before_hash', cv.str(s.before_hash)]);
        if (s.after_hash !== undefined) entries.push(['after_hash', cv.str(s.after_hash)]);
        if (s.stuttering !== undefined) entries.push(['stuttering', cv.bool(s.stuttering)]);
        if (s.diff !== undefined) entries.push(['diff', stateDiffToCoreValue(s.diff)]);
        entries.push([
          'issues',
          cv.arr((s.issues as TransitionIssue[]).map(transitionIssueToCoreValue)),
        ]);
        return cv.obj(entries);
      }),
    );
  }

  private buildExplainPayload(
    entry: RegisteredModelEntry,
    rawDiags: CoreDiagnostic[],
    trace: RuntimeDependencyTrace,
    staticGraph: StaticDependencyGraph,
    strip: string | undefined,
    targetPathFilter: string | undefined,
    diagIdFilter: string | undefined,
    maxDepth: number,
  ): {
    diagnosticsCv: CoreValue;
    violationsCv: CoreValue;
    editableInputsCv: CoreValue;
    nonEditableSlotsCv: CoreValue;
  } {
    const instByPath = new Map(trace.instances.map((i) => [i.path, i]));
    const constraintsById = new Map(trace.constraints.map((c) => [c.id, c]));

    const constraintMatchesDiagId = (cName: string, cId: string, diagId?: string): boolean =>
      !diagId || cName === diagId || cId.endsWith(`#${diagId}`) || diagId.endsWith(`.${cName}`);

    const diags: AgentDiagnostic[] = rawDiags.map((d) => {
      const normPath = normalizeTracePath(d.path, strip);
      const matched = trace.constraints.find(
        (c) => c.instance === normPath && constraintMatchesDiagId(c.name, c.id, d.id),
      );
      return {
        ...coreDiagToAgentDiag({ ...d, path: normPath }),
        ...(matched ? { rule_node_id: matched.id } : {}),
      };
    });

    const filteredDiags = diags.filter((d) => {
      if (
        targetPathFilter &&
        d.path !== targetPathFilter &&
        !d.path.startsWith(`${targetPathFilter}.`)
      ) {
        return false;
      }
      if (diagIdFilter) {
        if (
          d.id !== diagIdFilter &&
          d.rule_node_id !== diagIdFilter &&
          !d.id?.endsWith(`.${diagIdFilter}`) &&
          !d.rule_node_id?.endsWith(`#${diagIdFilter}`)
        ) {
          return false;
        }
      }
      return true;
    });

    const editableMap = new Map<
      string,
      {
        path: string;
        type_name: string;
        member: string;
        member_kind: 'required' | 'optional' | 'defaulted';
        reason: string;
      }
    >();
    const nonEditableMap = new Map<
      string,
      { path: string; type_name: string; member: string; member_kind: 'derived' | 'hidden' }
    >();

    const classifySlot = (
      slotKey: string,
    ): {
      instPath: string;
      typeName: string;
      member: string;
      kind: 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden';
    } | null => {
      const sp = splitSlotPath(slotKey);
      if (!sp) return null;
      const inst = instByPath.get(sp.instPath);
      if (!inst?.type) return null;
      const mk = entry.memberKinds.get(inst.type)?.get(sp.member);
      if (!mk) return null;
      return { instPath: sp.instPath, typeName: inst.type, member: sp.member, kind: mk };
    };

    const collectEditableSlice = (seedKeys: string[], reason: string): void => {
      const visited = new Set<string>();
      const queue: { key: string; depth: number }[] = seedKeys.map((key) => ({ key, depth: 0 }));
      while (queue.length > 0) {
        const { key, depth } = queue.shift()!;
        if (visited.has(key) || depth > maxDepth) continue;
        visited.add(key);

        const classified = classifySlot(key);
        if (classified) {
          if (classified.kind === 'derived' || classified.kind === 'hidden') {
            if (!nonEditableMap.has(key)) {
              nonEditableMap.set(key, {
                path: key,
                type_name: classified.typeName,
                member: classified.member,
                member_kind: classified.kind,
              });
            }
          } else if (!editableMap.has(key)) {
            editableMap.set(key, {
              path: key,
              type_name: classified.typeName,
              member: classified.member,
              member_kind: classified.kind,
              reason,
            });
          }
        }

        for (const dep of trace.forward[key] ?? []) {
          if (!visited.has(dep)) queue.push({ key: dep, depth: depth + 1 });
        }
      }
    };

    const violationsCv: CoreValue[] = [];
    for (const d of filteredDiags) {
      const matchedConstraint =
        (d.rule_node_id ? constraintsById.get(d.rule_node_id) : undefined) ??
        trace.constraints.find(
          (c) =>
            c.status === 'failed' &&
            c.instance === d.path &&
            constraintMatchesDiagId(c.name, c.id, d.id),
        );
      const instPath = matchedConstraint?.instance ?? d.path;
      const reads = matchedConstraint?.reads ?? trace.forward[d.path] ?? [];

      const refEdgeMap = new Map<string, RuntimeRefEdge>();
      const addRef = (r: RuntimeRefEdge) => {
        refEdgeMap.set(`${r.from}\0${r.slotPath}\0${r.to}`, r);
      };
      for (const r of trace.inboundRefs[instPath] ?? []) addRef(r);
      for (const r of trace.outboundRefs[instPath] ?? []) addRef(r);
      for (const r of trace.refs) {
        if (r.slotPath === d.path || r.from === instPath || r.to === instPath) addRef(r);
      }
      const refEdges = [...refEdgeMap.values()].sort(
        (a, b) => cmpLex(a.from, b.from) || cmpLex(a.slotPath, b.slotPath) || cmpLex(a.to, b.to),
      );

      const ruleId = matchedConstraint?.id ?? d.id ?? d.path;
      const upstreamDeps = matchedConstraint
        ? (trace.forwardTransitive[matchedConstraint.id] ?? [])
        : (trace.forwardTransitive[d.path] ?? []);
      const instNode = instByPath.get(instPath);
      const staticSymbolKey =
        instNode?.type && matchedConstraint
          ? `${instNode.type}#${matchedConstraint.name}`
          : instNode?.type;
      const downstreamDeps = dedupeSorted([
        ...(trace.reverseTransitive[instPath] ?? []),
        ...(staticSymbolKey ? (staticGraph.reverseTransitive[staticSymbolKey] ?? []) : []),
      ]);

      const seedKeys: string[] = [
        ...(matchedConstraint ? [matchedConstraint.id] : []),
        d.path,
        ...reads,
        ...refEdges.map((r) => r.slotPath),
      ];
      const reasonText = d.code ? `${d.code}: ${d.message}` : d.message;
      collectEditableSlice(seedKeys, reasonText);

      const vEntries: [string, CoreValue][] = [
        ['diagnostic', agentDiagToCoreValue(d)],
        ['rule_node_id', cv.str(ruleId)],
        ['instance_path', cv.str(instPath)],
        ...(matchedConstraint?.name !== undefined
          ? [['constraint_name', cv.str(matchedConstraint.name)] as [string, CoreValue]]
          : []),
        ['severity', cv.str(d.severity)],
        ['reads', cv.arr(reads.map(cv.str))],
        ['ref_edges', cv.arr(refEdges.map(refEdgeToCoreValue))],
        ['upstream_deps', cv.arr(upstreamDeps.map(cv.str))],
        ['downstream_dependents', cv.arr(downstreamDeps.map(cv.str))],
      ];
      violationsCv.push(cv.obj(vEntries));
    }

    const editableList = [...editableMap.values()].sort((a, b) => cmpLex(a.path, b.path));
    const nonEditableList = [...nonEditableMap.values()].sort((a, b) => cmpLex(a.path, b.path));

    return {
      diagnosticsCv: cv.arr(diags.map(agentDiagToCoreValue)),
      violationsCv: cv.arr(violationsCv),
      editableInputsCv: cv.arr(
        editableList.map((e) =>
          cv.obj([
            ['path', cv.str(e.path)],
            ['type_name', cv.str(e.type_name)],
            ['member', cv.str(e.member)],
            ['member_kind', cv.str(e.member_kind)],
            ['reason', cv.str(e.reason)],
          ]),
        ),
      ),
      nonEditableSlotsCv: cv.arr(
        nonEditableList.map((e) =>
          cv.obj([
            ['path', cv.str(e.path)],
            ['type_name', cv.str(e.type_name)],
            ['member', cv.str(e.member)],
            ['member_kind', cv.str(e.member_kind)],
          ]),
        ),
      ),
    };
  }

  private buildImpactPayload(
    entry: RegisteredModelEntry,
    mode: 'static' | 'runtime',
    staticGraph: StaticDependencyGraph,
    trace: RuntimeDependencyTrace | undefined,
    changedPaths: string[],
    symbolIds: string[],
    transitive: boolean,
  ): CoreValue {
    const seedStaticSet = new Set<string>(symbolIds);
    const seedRuntimeSet = new Set<string>();
    const inboundRefsMap = new Map<string, RuntimeRefEdge>();
    const instByPath = new Map((trace?.instances ?? []).map((i) => [i.path, i]));

    for (const rawP of changedPaths) {
      const norm = normalizeCandidateRuntimePath(rawP, entry);
      if (mode === 'runtime' && trace) {
        seedRuntimeSet.add(norm);
        const sp = splitSlotPath(norm);
        if (sp) {
          const inst = instByPath.get(sp.instPath);
          if (inst?.type) seedStaticSet.add(`${inst.type}.${sp.member}`);
          if (trace.inboundRefs[sp.instPath]) {
            for (const r of trace.inboundRefs[sp.instPath]) {
              inboundRefsMap.set(`${r.from}\0${r.slotPath}\0${r.to}`, r);
              seedRuntimeSet.add(
                `edge:${instByPath.get(r.from)?.type ?? ''}|${r.member}|${sp.instPath}`,
              );
            }
          }
          for (const r of trace.refs) {
            if (r.slotPath === norm || r.to === sp.instPath || r.from === sp.instPath) {
              inboundRefsMap.set(`${r.from}\0${r.slotPath}\0${r.to}`, r);
              const fromType = instByPath.get(r.from)?.type;
              if (fromType) {
                seedRuntimeSet.add(`edge:${fromType}|${r.member}|${r.to}`);
              }
            }
          }
        } else if (instByPath.has(norm)) {
          const tName = instByPath.get(norm)?.type;
          if (tName) seedStaticSet.add(`type:${tName}`);
          for (const r of trace.inboundRefs[norm] ?? []) {
            inboundRefsMap.set(`${r.from}\0${r.slotPath}\0${r.to}`, r);
          }
        }
      } else {
        const sp = splitSlotPath(rawP);
        if (sp) {
          const matchingNode = staticGraph.nodes.find((n) => n.id.endsWith(`.${sp.member}`));
          if (matchingNode) seedStaticSet.add(matchingNode.id);
        } else {
          seedStaticSet.add(rawP);
        }
      }
    }

    const staticRevMap = transitive ? staticGraph.reverseTransitive : staticGraph.reverse;
    const affectedSymbolsSet = new Set<string>();
    for (const s of seedStaticSet) {
      for (const dep of staticRevMap[s] ?? []) affectedSymbolsSet.add(dep);
    }

    const affectedSlotsSet = new Set<string>();
    const affectedConstraintsMap = new Map<
      string,
      { id: string; instance: string; name: string; severity: IrSeverity; current_status: string }
    >();

    if (trace) {
      const rtRevMap = transitive ? trace.reverseTransitive : trace.reverse;
      const runtimeReachable = new Set<string>();
      for (const s of seedRuntimeSet) {
        for (const dep of rtRevMap[s] ?? []) runtimeReachable.add(dep);
      }
      const constraintById = new Map(trace.constraints.map((c) => [c.id, c]));
      for (const dep of runtimeReachable) {
        if (dep.startsWith('assert:')) {
          const c = constraintById.get(dep);
          if (c) {
            affectedConstraintsMap.set(c.id, {
              id: c.id,
              instance: c.instance,
              name: c.name,
              severity: c.severity,
              current_status: c.status,
            });
          } else {
            affectedConstraintsMap.set(dep, {
              id: dep,
              instance: '',
              name: dep.slice('assert:'.length),
              severity: 'error',
              current_status: 'unknown',
            });
          }
        } else if (
          !dep.startsWith('edge:') &&
          !dep.startsWith('root:') &&
          !dep.startsWith('value:')
        ) {
          affectedSlotsSet.add(dep);
        }
      }
    }

    const staticNodeById = new Map(staticGraph.nodes.map((n) => [n.id, n]));
    if (mode === 'static') {
      for (const sym of affectedSymbolsSet) {
        const node = staticNodeById.get(sym);
        if (node?.kind === 'assert') {
          const hash = sym.indexOf('#');
          affectedConstraintsMap.set(sym, {
            id: sym,
            instance: '',
            name: hash >= 0 ? sym.slice(hash + 1) : sym,
            severity: node.severity ?? 'error',
            current_status: 'unknown',
          });
        }
      }
    }

    const requiredChecksSet = new Set<string>();
    for (const cid of affectedConstraintsMap.keys()) requiredChecksSet.add(cid);
    for (const sym of [...seedStaticSet, ...affectedSymbolsSet]) {
      const node = staticNodeById.get(sym);
      if (node?.kind === 'assert' || node?.kind === 'output') {
        requiredChecksSet.add(sym);
      }
    }

    const seedNodes = dedupeSorted(
      mode === 'runtime' ? [...seedRuntimeSet, ...seedStaticSet] : [...seedStaticSet],
    );
    const affectedSymbols = dedupeSorted([...affectedSymbolsSet]);
    const affectedSlots = dedupeSorted([...affectedSlotsSet]);
    const affectedConstraints = [...affectedConstraintsMap.values()].sort((a, b) =>
      cmpLex(a.id, b.id),
    );
    const inboundRefs = [...inboundRefsMap.values()].sort(
      (a, b) => cmpLex(a.from, b.from) || cmpLex(a.slotPath, b.slotPath) || cmpLex(a.to, b.to),
    );
    const requiredChecks = dedupeSorted([...requiredChecksSet]);

    return cv.obj([
      ['ok', cv.bool(true)],
      ['model_id', cv.str(entry.id)],
      ['contract_sha256', cv.str(entry.contract_sha256)],
      ['mode', cv.str(mode)],
      ['seed_nodes', cv.arr(seedNodes.map(cv.str))],
      ['affected_symbols', cv.arr(affectedSymbols.map(cv.str))],
      ['affected_slots', cv.arr(affectedSlots.map(cv.str))],
      [
        'affected_constraints',
        cv.arr(
          affectedConstraints.map((c) =>
            cv.obj([
              ['id', cv.str(c.id)],
              ['instance', cv.str(c.instance)],
              ['name', cv.str(c.name)],
              ['severity', cv.str(c.severity)],
              ['current_status', cv.str(c.current_status)],
            ]),
          ),
        ),
      ],
      ['inbound_references', cv.arr(inboundRefs.map(refEdgeToCoreValue))],
      ['required_checks', cv.arr(requiredChecks.map(cv.str))],
    ]);
  }
}

// ---------------- transport-neutral JSON-RPC 2.0 McpServerCore ----------------

function rpcResult(id: CoreValue, result: CoreValue): CoreValue {
  return cv.obj([
    ['jsonrpc', cv.str('2.0')],
    ['id', id],
    ['result', result],
  ]);
}

function rpcError(id: CoreValue, code: number, message: string): CoreValue {
  return cv.obj([
    ['jsonrpc', cv.str('2.0')],
    ['id', id],
    [
      'error',
      cv.obj([
        ['code', cv.int(code)],
        ['message', cv.str(message)],
      ]),
    ],
  ]);
}

export class McpServerCore {
  readonly workspace: AgentWorkspace;

  constructor(workspace: AgentWorkspace) {
    this.workspace = workspace;
  }

  /** Handle one UTF-8 JSON-RPC 2.0 line, returning canonical single-line JSON or `null` for notifications. */
  handleLine(line: string): string | null {
    const trimmed = line.trim();
    if (!trimmed) return null;
    let coreMsg: CoreValue;
    try {
      coreMsg = jsonToCoreValue(trimmed);
    } catch {
      return coreValueToJson(rpcError(cv.null(), -32700, 'parse error'));
    }
    const res = this.handleCoreMessage(coreMsg);
    return res ? coreValueToJson(res) : null;
  }

  /** Handle one decoded lossless JSON-RPC 2.0 `CoreValue` message. */
  handleCoreMessage(msg: CoreValue): CoreValue | null {
    if (msg.k !== 'object') {
      return rpcError(cv.null(), -32600, 'invalid request');
    }
    const idVal = coreObjGet(msg, 'id');
    const jsonrpcVal = coreObjGet(msg, 'jsonrpc');
    const methodVal = coreObjGet(msg, 'method');
    if (jsonrpcVal?.k !== 'string' || jsonrpcVal.v !== '2.0' || methodVal?.k !== 'string') {
      if (idVal === undefined) return null;
      return rpcError(idVal, -32600, 'invalid request');
    }

    const method = methodVal.v;
    const paramsVal = coreObjGet(msg, 'params');

    // Notifications produce no response.
    if (idVal === undefined) {
      return null;
    }

    switch (method) {
      case 'initialize': {
        const reqVer =
          paramsVal?.k === 'object' ? coreObjGet(paramsVal, 'protocolVersion') : undefined;
        const negotiated =
          reqVer?.k === 'string' && reqVer.v === MCP_LEGACY_PROTOCOL_VERSION
            ? MCP_LEGACY_PROTOCOL_VERSION
            : MCP_PROTOCOL_VERSION;
        return rpcResult(
          idVal,
          cv.obj([
            ['protocolVersion', cv.str(negotiated)],
            [
              'capabilities',
              cv.obj([
                ['tools', cv.obj([['listChanged', cv.bool(false)]])],
                [
                  'resources',
                  cv.obj([
                    ['subscribe', cv.bool(false)],
                    ['listChanged', cv.bool(false)],
                  ]),
                ],
              ]),
            ],
            [
              'serverInfo',
              cv.obj([
                ['name', cv.str('decl-mcp')],
                ['version', cv.str(VERSION)],
              ]),
            ],
          ]),
        );
      }

      case 'ping':
        return rpcResult(idVal, cv.obj([]));

      case 'tools/list': {
        const tools = this.workspace.toToolDefinitions('mcp');
        return rpcResult(idVal, cv.obj([['tools', jsArgToCoreValue(tools)]]));
      }

      case 'tools/call': {
        if (paramsVal?.k !== 'object') {
          return rpcError(idVal, -32602, 'tools/call requires params object');
        }
        const nameVal = coreObjGet(paramsVal, 'name');
        if (nameVal?.k !== 'string' || !nameVal.v) {
          return rpcError(idVal, -32602, 'tools/call requires string params.name');
        }
        const argsVal = coreObjGet(paramsVal, 'arguments') ?? cv.obj([]);
        if (argsVal.k !== 'object') {
          return rpcError(idVal, -32602, 'tools/call params.arguments must be an object');
        }
        const res = this.workspace.callToolCore(nameVal.v, argsVal);
        return rpcResult(
          idVal,
          cv.obj([
            [
              'content',
              cv.arr([
                cv.obj([
                  ['type', cv.str('text')],
                  ['text', cv.str(res.content_json)],
                ]),
              ]),
            ],
            ['structuredContent', res.content_core],
            ['isError', cv.bool(res.is_error)],
          ]),
        );
      }

      case 'resources/list': {
        const list: CoreValue[] = [];
        for (const id of this.workspace.registeredModelIds()) {
          const encId = encodeURIComponent(id);
          list.push(
            cv.obj([
              ['uri', cv.str(`decl://models/${encId}/summary`)],
              ['name', cv.str(`${id} summary`)],
              ['mimeType', cv.str('application/json')],
            ]),
            cv.obj([
              ['uri', cv.str(`decl://models/${encId}/ir`)],
              ['name', cv.str(`${id} decl-ir/v1`)],
              ['mimeType', cv.str('application/json')],
            ]),
            cv.obj([
              ['uri', cv.str(`decl://models/${encId}/schema`)],
              ['name', cv.str(`${id} JSON Schema`)],
              ['mimeType', cv.str('application/schema+json')],
            ]),
          );
        }
        for (const id of this.workspace.registeredTransitionIds()) {
          const encId = encodeURIComponent(id);
          list.push(
            cv.obj([
              ['uri', cv.str(`decl://transitions/${encId}/summary`)],
              ['name', cv.str(`${id} transition summary`)],
              ['mimeType', cv.str('application/json')],
            ]),
            cv.obj([
              ['uri', cv.str(`decl://transitions/${encId}/ir`)],
              ['name', cv.str(`${id} decl-transition/v1`)],
              ['mimeType', cv.str('application/json')],
            ]),
          );
        }
        list.push(
          cv.obj([
            ['uri', cv.str('decl://audit/log')],
            ['name', cv.str('Audit chain log')],
            ['mimeType', cv.str('application/json')],
          ]),
        );
        return rpcResult(idVal, cv.obj([['resources', cv.arr(list)]]));
      }

      case 'resources/read': {
        if (paramsVal?.k !== 'object') {
          return rpcError(idVal, -32602, 'resources/read requires params object');
        }
        const uriVal = coreObjGet(paramsVal, 'uri');
        if (uriVal?.k !== 'string' || !uriVal.v) {
          return rpcError(idVal, -32602, 'resources/read requires string params.uri');
        }
        const read = this.workspace.readResource(uriVal.v);
        if (!read) {
          return rpcError(idVal, -32602, `resource not found: ${uriVal.v}`);
        }
        return rpcResult(
          idVal,
          cv.obj([
            [
              'contents',
              cv.arr([
                cv.obj([
                  ['uri', cv.str(uriVal.v)],
                  ['mimeType', cv.str(read.mimeType)],
                  ['text', cv.str(read.text)],
                ]),
              ]),
            ],
          ]),
        );
      }

      default:
        return rpcError(idVal, -32601, `method not found: ${method}`);
    }
  }
}

export type McpServerIo = {
  send: (line: string) => void;
};

/** Connect an `AgentWorkspace` over any newline-delimited JSON-RPC transport (stdio, Worker, in-memory). */
export function connectMcpServer(
  workspace: AgentWorkspace,
  io: McpServerIo,
): (line: string) => void {
  const core = new McpServerCore(workspace);
  return (line: string): void => {
    const out = core.handleLine(line);
    if (out !== null) io.send(out);
  };
}
