/**
 * Stage 3: Portable State Transitions (`decl-transition/v1`), Persistent Entity Identity,
 * Identity-Aware `ref<T>` Diff, 6-Phase Contract Execution, Stuttering-Safe Incremental Checks,
 * Bounded Traces, 3-Way Concurrent Merge Verification, and Pure Host Adapters.
 *
 * Imports zero parser (`./parse.ts`), tree-sitter/WASM, or Node built-in modules.
 */

import {
  canonicalFloat,
  IR_VERSION,
  parseIr,
  serializeIr,
  validateIrEnvelope,
  type CoreDiagnostic,
  type IrArrItem,
  type IrBound,
  type IrDecl,
  type IrElseTail,
  type IrEnvelope,
  type IrExpr,
  type IrForClause,
  type IrMatchArm,
  type IrMember,
  type IrObjEntry,
  type IrScalar,
  type IrSeverity,
  type IrTemplatePart,
  type IrType,
} from './ir.ts';
import {
  compileModel,
  CompiledModel,
  coreValueToJson,
  cv,
  type CoreInput,
  type CoreValue,
  type ModelSummary,
  type StaticDependencyGraph,
} from './core-model.ts';
import {
  Assert,
  buildSchemaIrEnvelope,
  SchemaExpr,
  SchemaExprKind,
  SchemaKind,
  toIrExpr,
  type AssertSpec,
  type DiagnosticDef,
  type ExprLike,
  type RefPath,
  type TSchema,
  type WhenSpec,
} from './schema.ts';
import {
  cmpPath,
  dotSpellable,
  mapKey,
  parsePath,
  pathStr,
  segText,
  type Seg,
} from './semantics.ts';
import { sha256Hex } from './host.ts';

// ---------------- wire format & diagnostics ----------------

export const TRANSITION_IR_VERSION = '1.0';

export type TransitionPhase =
  | 'ir'
  | 'compile'
  | 'before_state'
  | 'event'
  | 'precondition'
  | 'compute'
  | 'after_state'
  | 'identity'
  | 'frame'
  | 'entity_invariant'
  | 'postcondition'
  | 'state_invariant';

export type TransitionIssue = {
  phase: TransitionPhase;
  code?: string;
  id?: string;
  severity: IrSeverity;
  message: string;
  path: string;
  decl_path: string;
  before_path?: string;
  after_path?: string;
  event_path?: string;
  entity?: { type: string; key: string };
};

export type IrEntityIdentity = {
  type: string;
  key: string[];
  scope: 'universe' | 'parent';
  separator?: string;
};

export type MonotonicDirection =
  'non_decreasing' | 'strictly_increasing' | 'non_increasing' | 'strictly_decreasing';

export type IrEntityInvariant =
  | {
      kind: 'immutable';
      name: string;
      type: string;
      fields: string[];
      severity?: IrSeverity;
      tail?: IrElseTail;
    }
  | {
      kind: 'monotonic';
      name: string;
      type: string;
      field: string;
      direction: MonotonicDirection;
      severity?: IrSeverity;
      tail?: IrElseTail;
    }
  | {
      kind: 'on_matched' | 'on_added' | 'on_removed';
      name: string;
      type: string;
      cond: IrExpr;
      severity?: IrSeverity;
      tail?: IrElseTail;
    };

export type IrMutableEntityRule = {
  type: string;
  keys_expr?: IrExpr;
  fields?: string[];
};

export type IrFramePolicy = {
  default: 'preserve_unmentioned' | 'allow_all';
  mutable_entities?: IrMutableEntityRule[];
  allow_add?: string[];
  forbid_add?: string[];
  allow_remove?: string[];
  forbid_remove?: string[];
};

export type IrTransitionDef = {
  name: string;
  kind: 'function' | 'relation';
  tag_field?: string;
  tag_value?: IrScalar;
  event_type?: IrType;
  preconditions: IrMember[];
  compute?: IrExpr;
  frame?: IrFramePolicy;
  postconditions: IrMember[];
};

export type TransitionIrEnvelope = {
  transition_ir_version: string;
  name: string;
  state_model: IrEnvelope;
  state_type: string;
  event_model?: IrEnvelope;
  identities: IrEntityIdentity[];
  entity_invariants: IrEntityInvariant[];
  state_invariants: IrMember[];
  transitions: IrTransitionDef[];
  diagnostics: IrDecl[];
  extensions: string[];
};

export type TransitionParseResult = {
  ok: boolean;
  envelope?: TransitionIrEnvelope;
  diagnostics: TransitionIssue[];
};

export class TransitionError extends Error {
  readonly issues: TransitionIssue[];

  constructor(issues: TransitionIssue[], message?: string) {
    const first = issues[0];
    super(
      message ??
        (first
          ? `[${first.phase}] ${first.path || '$'}: ${first.message}`
          : 'transition validation failed'),
    );
    this.name = 'TransitionError';
    this.issues = issues;
  }
}

const PHASE_ORDER: Record<TransitionPhase, number> = {
  ir: 0,
  compile: 1,
  before_state: 2,
  event: 3,
  precondition: 4,
  compute: 5,
  after_state: 6,
  identity: 7,
  frame: 8,
  entity_invariant: 9,
  postcondition: 10,
  state_invariant: 11,
};

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function makeIssue(
  phase: TransitionPhase,
  severity: IrSeverity,
  message: string,
  path: string,
  declPath: string,
  opts?: {
    code?: string;
    id?: string;
    before_path?: string;
    after_path?: string;
    event_path?: string;
    entity?: { type: string; key: string };
  },
): TransitionIssue {
  const out: TransitionIssue = {
    phase,
    ...(opts?.code !== undefined ? { code: opts.code } : {}),
    ...(opts?.id !== undefined ? { id: opts.id } : {}),
    severity,
    message,
    path,
    decl_path: declPath,
    ...(opts?.before_path !== undefined ? { before_path: opts.before_path } : {}),
    ...(opts?.after_path !== undefined ? { after_path: opts.after_path } : {}),
    ...(opts?.event_path !== undefined ? { event_path: opts.event_path } : {}),
    ...(opts?.entity !== undefined
      ? { entity: { type: opts.entity.type, key: opts.entity.key } }
      : {}),
  };
  return out;
}

function parseIssueSegs(raw: string): Seg[] {
  if (!raw || raw === '$') return ['$'];
  const m = /^(?:\$|[A-Za-z_][A-Za-z0-9_]*)/.exec(raw);
  const root = m ? m[0] : '$';
  try {
    return parsePath(raw, root);
  } catch {
    return ['$', mapKey(raw)];
  }
}

function normalizeModelDeclPath(rawPath: string, stripRoot?: string): string {
  if (!rawPath) return '$';
  try {
    const segs = parsePath(rawPath, '$');
    if (stripRoot && segs.length > 0 && segText(segs[0]) === stripRoot) {
      return pathStr(['$', ...segs.slice(1)]);
    }
    return pathStr(segs);
  } catch {
    return rawPath;
  }
}

function scopePathFromDeclPath(
  scope: 'before' | 'after' | 'event' | undefined,
  declPath: string,
): string {
  if (!scope) return declPath || '$';
  if (!declPath || declPath === '$') return scope;
  if (declPath.startsWith('$.') || declPath.startsWith('$[')) return scope + declPath.slice(1);
  return `${scope}.${declPath}`;
}

export function sortTransitionIssues(issues: TransitionIssue[]): TransitionIssue[] {
  const seen = new Set<string>();
  const deduped: TransitionIssue[] = [];
  for (const iss of issues) {
    const key = [
      iss.phase,
      iss.code ?? '',
      iss.id ?? '',
      iss.severity,
      iss.path,
      iss.decl_path,
      iss.before_path ?? '',
      iss.after_path ?? '',
      iss.event_path ?? '',
      iss.entity ? `${iss.entity.type}:${iss.entity.key}` : '',
      iss.message,
    ].join('\0');
    if (!seen.has(key)) {
      seen.add(key);
      deduped.push(iss);
    }
  }
  deduped.sort((a, b) => {
    const p = PHASE_ORDER[a.phase] - PHASE_ORDER[b.phase];
    if (p !== 0) return p;
    const pc = cmpPath(parseIssueSegs(a.path), parseIssueSegs(b.path));
    if (pc !== 0) return pc;
    const aid = a.id ?? '';
    const bid = b.id ?? '';
    if (aid !== bid) return aid < bid ? -1 : 1;
    if (a.message !== b.message) return a.message < b.message ? -1 : 1;
    return 0;
  });
  return deduped;
}

function hasErrorIssues(issues: readonly TransitionIssue[]): boolean {
  return issues.some((i) => i.severity === 'error');
}

function coreDiagToPhaseIssue(
  d: CoreDiagnostic,
  phase: TransitionPhase,
  stripRoot: string | undefined,
  scope: 'before' | 'after' | 'event' | undefined,
  opts?: { idOverride?: string; entity?: { type: string; key: string } },
): TransitionIssue {
  const declPath = normalizeModelDeclPath(d.path, stripRoot);
  const path = scopePathFromDeclPath(scope, declPath);
  return makeIssue(phase, d.severity, d.message, path, declPath, {
    code: d.code,
    id: opts?.idOverride ?? d.id,
    ...(scope === 'before' ? { before_path: declPath } : {}),
    ...(scope === 'after' ? { after_path: declPath } : {}),
    ...(scope === 'event' ? { event_path: declPath } : {}),
    ...(opts?.entity ? { entity: opts.entity } : {}),
  });
}

// ---------------- canonical JSON & state hashing ----------------

function canonicalUnknownToJson(val: unknown): string {
  if (val === null || val === undefined) return 'null';
  if (typeof val === 'boolean') return val ? 'true' : 'false';
  if (typeof val === 'bigint') return val.toString();
  if (typeof val === 'number') {
    if (!Number.isFinite(val)) throw new Error('non-finite number in stateHash');
    if (Number.isInteger(val)) return String(Object.is(val, -0) ? 0 : val);
    return canonicalFloat(val);
  }
  if (typeof val === 'string') return JSON.stringify(val);
  if (Array.isArray(val)) return `[${val.map((x) => canonicalUnknownToJson(x)).join(',')}]`;
  if (typeof val === 'object') {
    const entries = Object.entries(val as Record<string, unknown>)
      .filter(([, v]) => v !== undefined)
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    return `{${entries.map(([k, v]) => `${JSON.stringify(k)}:${canonicalUnknownToJson(v)}`).join(',')}}`;
  }
  throw new Error(`unsupported value type in stateHash: ${typeof val}`);
}

function canonicalCoreValueToJson(val: CoreValue): string {
  switch (val.k) {
    case 'null':
      return 'null';
    case 'bool':
      return val.v ? 'true' : 'false';
    case 'int':
      return val.v.toString();
    case 'float':
      if (!Number.isFinite(val.v)) throw new Error('non-finite number in stateHash');
      return canonicalFloat(Object.is(val.v, -0) ? 0 : val.v);
    case 'string':
      return JSON.stringify(val.v);
    case 'array':
      return `[${val.items.map(canonicalCoreValueToJson).join(',')}]`;
    case 'object': {
      const sorted = [...val.entries].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
      return `{${sorted.map(([k, v]) => `${JSON.stringify(k)}:${canonicalCoreValueToJson(v)}`).join(',')}}`;
    }
  }
}

function isCoreValueShape(v: unknown): v is CoreValue {
  if (!isPlainObject(v)) return false;
  return (
    v.k === 'null' ||
    v.k === 'bool' ||
    v.k === 'int' ||
    v.k === 'float' ||
    v.k === 'string' ||
    v.k === 'array' ||
    v.k === 'object'
  );
}

/**
 * Compute deterministic lowercase SHA-256 hex digest of a state snapshot or CoreValue.
 */
export function stateHash(
  state: unknown,
  schemaOrTransition?: TSchema<any, any, any> | CompiledTransition<any, any>,
): string {
  if (schemaOrTransition instanceof CompiledTransition) {
    const core = schemaOrTransition.toCanonicalStateCoreValue(state);
    return sha256Hex([canonicalCoreValueToJson(core)]);
  }
  if (isPlainObject(schemaOrTransition) && SchemaKind in schemaOrTransition) {
    const { envelope } = buildSchemaIrEnvelope(schemaOrTransition);
    const mod = envelope.modules.find((m) => m.id === envelope.entry);
    const types = new Map<string, IrType>();
    let rootType: IrType | undefined;
    if (mod) {
      for (const d of mod.declarations) {
        if (d.d === 'type') types.set(d.name, d.type);
        if (d.d === 'input' && d.name === '__value') rootType = d.type;
      }
    }
    return sha256Hex([canonicalCoreValueToJson(irJsToCoreValue(state, rootType, types))]);
  }
  if (isCoreValueShape(state)) {
    return sha256Hex([canonicalCoreValueToJson(state)]);
  }
  return sha256Hex([canonicalUnknownToJson(state)]);
}

// ---------------- wire serialization (`decl-transition/v1`) ----------------

function encScalar(s: IrScalar): string {
  switch (s.k) {
    case 'int':
    case 'float':
    case 'string':
      return `{"k":${JSON.stringify(s.k)},"v":${JSON.stringify(s.v)}}`;
    case 'bool':
      return `{"k":"bool","v":${s.v ? 'true' : 'false'}}`;
    case 'null':
      return '{"k":"null"}';
  }
}

function encBound(b: IrBound): string {
  return b.k === 'const'
    ? `{"k":"const","name":${JSON.stringify(b.name)}}`
    : `{"k":${JSON.stringify(b.k)},"v":${JSON.stringify(b.v)}}`;
}

function encTemplatePart(p: IrTemplatePart): string {
  return p.k === 'text'
    ? `{"k":"text","v":${JSON.stringify(p.v)}}`
    : `{"k":"expr","expr":${encExpr(p.expr)}}`;
}

function encElseTail(tail: IrElseTail): string {
  return tail.t === 'inline'
    ? `{"t":"inline","severity":${JSON.stringify(tail.severity)},"template":[${tail.template.map(encTemplatePart).join(',')}]}`
    : `{"t":"ref","name":${JSON.stringify(tail.name)},"args":[${tail.args.map(encExpr).join(',')}]}`;
}

function encForClause(c: IrForClause): string {
  return `{"v":${JSON.stringify(c.v)},"iter":${encExpr(c.iter)},"filters":[${c.filters.map(encExpr).join(',')}]}`;
}

function encObjEntry(e: IrObjEntry): string {
  return e.kind === 'kv'
    ? `{"kind":"kv","key":${JSON.stringify(e.key)},"val":${encExpr(e.val)}}`
    : `{"kind":"spread","expr":${encExpr(e.expr)}}`;
}

function encArrItem(it: IrArrItem): string {
  return `{"spread":${it.spread ? 'true' : 'false'},"expr":${encExpr(it.expr)}}`;
}

function encMatchArm(a: IrMatchArm): string {
  const parts = [`"v":${JSON.stringify(a.v)}`];
  if (a.type) parts.push(`"type":${encType(a.type)}`);
  parts.push(`"body":${encExpr(a.body)}`);
  return `{${parts.join(',')}}`;
}

function encMember(m: IrMember): string {
  const parts: string[] = [`"m":${JSON.stringify(m.m)}`];
  switch (m.m) {
    case 'required':
    case 'optional':
      parts.push(`"name":${JSON.stringify(m.name)}`);
      parts.push(`"type":${encType(m.type)}`);
      break;
    case 'defaulted':
      parts.push(`"name":${JSON.stringify(m.name)}`);
      parts.push(`"type":${encType(m.type)}`);
      parts.push(`"expr":${encExpr(m.expr)}`);
      break;
    case 'derived':
    case 'hidden':
      parts.push(`"name":${JSON.stringify(m.name)}`);
      if (m.type) parts.push(`"type":${encType(m.type)}`);
      parts.push(`"expr":${encExpr(m.expr)}`);
      break;
    case 'context':
      parts.push(`"variable":${JSON.stringify(m.variable)}`);
      parts.push(`"type":${encType(m.type)}`);
      break;
    case 'assert':
      parts.push(`"name":${JSON.stringify(m.name)}`);
      parts.push(`"cond":${encExpr(m.cond)}`);
      if (m.tail) parts.push(`"tail":${encElseTail(m.tail)}`);
      break;
    case 'when':
      parts.push(`"cond":${encExpr(m.cond)}`);
      parts.push(`"body":[${m.body.map(encMember).join(',')}]`);
      break;
  }
  return `{${parts.join(',')}}`;
}

function encType(ty: IrType): string {
  switch (ty.k) {
    case 'prim':
      return `{"k":"prim","name":${JSON.stringify(ty.name)}}`;
    case 'lit':
      return `{"k":"lit","value":${encScalar(ty.value)}}`;
    case 'range':
      return `{"k":"range","lo":${encBound(ty.lo)},"hi":${encBound(ty.hi)},"excl":${ty.excl ? 'true' : 'false'}}`;
    case 'pattern':
      return `{"k":"pattern","re":${JSON.stringify(ty.re)}}`;
    case 'record':
      return `{"k":"record","members":[${ty.members.map(encMember).join(',')}],"open":${ty.open ? 'true' : 'false'}}`;
    case 'map':
      return `{"k":"map","key":${encType(ty.key)},"val":${encType(ty.val)}}`;
    case 'array': {
      const p = [`"k":"array"`, `"elem":${encType(ty.elem)}`];
      if (ty.lo) p.push(`"lo":${encBound(ty.lo)}`);
      if (ty.hi) p.push(`"hi":${encBound(ty.hi)}`);
      if (ty.excl !== undefined) p.push(`"excl":${ty.excl ? 'true' : 'false'}`);
      return `{${p.join(',')}}`;
    }
    case 'union':
    case 'isect':
      return `{"k":${JSON.stringify(ty.k)},"arms":[${ty.arms.map(encType).join(',')}]}`;
    case 'func':
      return `{"k":"func","params":[${ty.params.map(encType).join(',')}],"ret":${encType(ty.ret)}}`;
    case 'named': {
      const p = [
        `"k":"named"`,
        `"name":${JSON.stringify(ty.name)}`,
        `"args":[${ty.args.map(encType).join(',')}]`,
      ];
      if (ty.preds) p.push(`"preds":[${ty.preds.map(encExpr).join(',')}]`);
      if (ty.ext) p.push(`"ext":${encType(ty.ext)}`);
      return `{${p.join(',')}}`;
    }
  }
}

function encExpr(ex: IrExpr): string {
  switch (ex.e) {
    case 'lit':
      return `{"e":"lit","value":${encScalar(ex.value)}}`;
    case 'quantity':
      return `{"e":"quantity","num":${JSON.stringify(ex.num)},"unit":${JSON.stringify(ex.unit)}}`;
    case 'template':
      return `{"e":"template","parts":[${ex.parts.map(encTemplatePart).join(',')}]}`;
    case 'name':
      return `{"e":"name","name":${JSON.stringify(ex.name)}}`;
    case 'ctx':
      return `{"e":"ctx","name":${JSON.stringify(ex.name)}}`;
    case 'referrers':
      return `{"e":"referrers","type":${JSON.stringify(ex.type)},"member":${JSON.stringify(ex.member)}}`;
    case 'obj':
      return `{"e":"obj","entries":[${ex.entries.map(encObjEntry).join(',')}]}`;
    case 'arr':
      return `{"e":"arr","items":[${ex.items.map(encArrItem).join(',')}]}`;
    case 'comp':
      return `{"e":"comp","head":${encExpr(ex.head)},"clauses":[${ex.clauses.map(encForClause).join(',')}]}`;
    case 'mapcomp':
      return `{"e":"mapcomp","key":${encExpr(ex.key)},"val":${encExpr(ex.val)},"clauses":[${ex.clauses.map(encForClause).join(',')}]}`;
    case 'bin':
      return `{"e":"bin","op":${JSON.stringify(ex.op)},"l":${encExpr(ex.l)},"r":${encExpr(ex.r)}}`;
    case 'un':
      return `{"e":"un","op":${JSON.stringify(ex.op)},"x":${encExpr(ex.x)}}`;
    case 'if':
      return `{"e":"if","c":${encExpr(ex.c)},"t":${encExpr(ex.t)},"f":${encExpr(ex.f)}}`;
    case 'lambda':
      return `{"e":"lambda","params":[${ex.params.map((p) => JSON.stringify(p)).join(',')}],"body":${encExpr(ex.body)}}`;
    case 'call':
      return `{"e":"call","fn":${encExpr(ex.fn)},"args":[${ex.args.map(encExpr).join(',')}]}`;
    case 'member': {
      const p = [`"e":"member"`, `"x":${encExpr(ex.x)}`, `"name":${JSON.stringify(ex.name)}`];
      if (ex.safe !== undefined) p.push(`"safe":${ex.safe ? 'true' : 'false'}`);
      return `{${p.join(',')}}`;
    }
    case 'index':
      return `{"e":"index","x":${encExpr(ex.x)},"i":${encExpr(ex.i)}}`;
    case 'with':
      return `{"e":"with","base":${encExpr(ex.base)},"patch":${encExpr(ex.patch)}}`;
    case 'pattern':
      return `{"e":"pattern","re":${JSON.stringify(ex.re)}}`;
    case 'match':
      return `{"e":"match","subject":${encExpr(ex.subject)},"arms":[${ex.arms.map(encMatchArm).join(',')}]}`;
  }
}

function encDiagDecl(decl: IrDecl): string {
  if (decl.d !== 'diagnostic') return JSON.stringify(decl);
  const params = decl.params.map(
    (p) => `{"name":${JSON.stringify(p.name)},"type":${encType(p.type)}}`,
  );
  const parts = [
    `"d":"diagnostic"`,
    `"name":${JSON.stringify(decl.name)}`,
    `"params":[${params.join(',')}]`,
    `"severity":${JSON.stringify(decl.severity)}`,
    `"template":[${decl.template.map(encTemplatePart).join(',')}]`,
  ];
  if (decl.exported !== undefined) parts.push(`"exported":${decl.exported ? 'true' : 'false'}`);
  return `{${parts.join(',')}}`;
}

function encIdentity(id: IrEntityIdentity): string {
  const parts = [
    `"type":${JSON.stringify(id.type)}`,
    `"key":${JSON.stringify(id.key)}`,
    `"scope":${JSON.stringify(id.scope)}`,
  ];
  if (id.separator !== undefined) parts.push(`"separator":${JSON.stringify(id.separator)}`);
  return `{${parts.join(',')}}`;
}

function encEntityInvariant(ei: IrEntityInvariant): string {
  const parts = [
    `"kind":${JSON.stringify(ei.kind)}`,
    `"name":${JSON.stringify(ei.name)}`,
    `"type":${JSON.stringify(ei.type)}`,
  ];
  if (ei.kind === 'immutable') {
    parts.push(`"fields":${JSON.stringify(ei.fields)}`);
  } else if (ei.kind === 'monotonic') {
    parts.push(`"field":${JSON.stringify(ei.field)}`);
    parts.push(`"direction":${JSON.stringify(ei.direction)}`);
  } else {
    parts.push(`"cond":${encExpr(ei.cond)}`);
  }
  if (ei.severity !== undefined) parts.push(`"severity":${JSON.stringify(ei.severity)}`);
  if (ei.tail !== undefined) parts.push(`"tail":${encElseTail(ei.tail)}`);
  return `{${parts.join(',')}}`;
}

function encMutableEntityRule(r: IrMutableEntityRule): string {
  const parts = [`"type":${JSON.stringify(r.type)}`];
  if (r.keys_expr !== undefined) parts.push(`"keys_expr":${encExpr(r.keys_expr)}`);
  if (r.fields !== undefined) parts.push(`"fields":${JSON.stringify(r.fields)}`);
  return `{${parts.join(',')}}`;
}

function encFramePolicy(fp: IrFramePolicy): string {
  const parts = [`"default":${JSON.stringify(fp.default)}`];
  if (fp.mutable_entities !== undefined) {
    parts.push(`"mutable_entities":[${fp.mutable_entities.map(encMutableEntityRule).join(',')}]`);
  }
  if (fp.allow_add !== undefined) parts.push(`"allow_add":${JSON.stringify(fp.allow_add)}`);
  if (fp.forbid_add !== undefined) parts.push(`"forbid_add":${JSON.stringify(fp.forbid_add)}`);
  if (fp.allow_remove !== undefined)
    parts.push(`"allow_remove":${JSON.stringify(fp.allow_remove)}`);
  if (fp.forbid_remove !== undefined)
    parts.push(`"forbid_remove":${JSON.stringify(fp.forbid_remove)}`);
  return `{${parts.join(',')}}`;
}

function encTransitionDef(tr: IrTransitionDef): string {
  const parts = [`"name":${JSON.stringify(tr.name)}`, `"kind":${JSON.stringify(tr.kind)}`];
  if (tr.tag_field !== undefined) parts.push(`"tag_field":${JSON.stringify(tr.tag_field)}`);
  if (tr.tag_value !== undefined) parts.push(`"tag_value":${encScalar(tr.tag_value)}`);
  if (tr.event_type !== undefined) parts.push(`"event_type":${encType(tr.event_type)}`);
  parts.push(`"preconditions":[${tr.preconditions.map(encMember).join(',')}]`);
  if (tr.compute !== undefined) parts.push(`"compute":${encExpr(tr.compute)}`);
  if (tr.frame !== undefined) parts.push(`"frame":${encFramePolicy(tr.frame)}`);
  parts.push(`"postconditions":[${tr.postconditions.map(encMember).join(',')}]`);
  return `{${parts.join(',')}}`;
}

export function serializeTransitionIr(envelope: TransitionIrEnvelope): string {
  const parts = [
    `"transition_ir_version":${JSON.stringify(envelope.transition_ir_version)}`,
    `"name":${JSON.stringify(envelope.name)}`,
    `"state_model":${serializeIr(envelope.state_model)}`,
    `"state_type":${JSON.stringify(envelope.state_type)}`,
  ];
  if (envelope.event_model !== undefined) {
    parts.push(`"event_model":${serializeIr(envelope.event_model)}`);
  }
  parts.push(`"identities":[${envelope.identities.map(encIdentity).join(',')}]`);
  parts.push(
    `"entity_invariants":[${envelope.entity_invariants.map(encEntityInvariant).join(',')}]`,
  );
  parts.push(`"state_invariants":[${envelope.state_invariants.map(encMember).join(',')}]`);
  parts.push(`"transitions":[${envelope.transitions.map(encTransitionDef).join(',')}]`);
  parts.push(`"diagnostics":[${envelope.diagnostics.map(encDiagDecl).join(',')}]`);
  parts.push(`"extensions":${JSON.stringify(envelope.extensions)}`);
  return `{${parts.join(',')}}`;
}

function canonicalizeTransitionEnvelope(env: TransitionIrEnvelope): TransitionIrEnvelope {
  return JSON.parse(serializeTransitionIr(env)) as TransitionIrEnvelope;
}

// ---------------- Wire validation (`E1001`–`E1003`) ----------------

function collectEnvelopeEntryDecls(env: unknown): IrDecl[] {
  if (!isPlainObject(env) || !Array.isArray(env.modules) || typeof env.entry !== 'string') {
    return [];
  }
  for (const m of env.modules) {
    if (isPlainObject(m) && m.id === env.entry && Array.isArray(m.declarations)) {
      return m.declarations as IrDecl[];
    }
  }
  return [];
}

function sharedDeclsForValidation(
  stateDecls: IrDecl[],
  eventDecls: IrDecl[],
  diagDecls: IrDecl[],
): IrDecl[] {
  const out: IrDecl[] = [];
  const seen = new Set<string>();
  for (const list of [stateDecls, eventDecls, diagDecls]) {
    for (const d of list) {
      if (d.d === 'type' || d.d === 'diagnostic' || d.d === 'dimension' || d.d === 'unit') {
        const key = `${d.d}:${d.name}`;
        if (!seen.has(key)) {
          seen.add(key);
          out.push(d);
        }
      }
    }
  }
  return out;
}

function validateIrSubnode(
  node:
    | { kind: 'members'; members: unknown }
    | { kind: 'expr'; expr: unknown }
    | { kind: 'type'; type: unknown },
  path: string,
  declsContext: IrDecl[],
  out: TransitionIssue[],
  label: string,
): void {
  let decl: IrDecl;
  if (node.kind === 'members') {
    if (!Array.isArray(node.members)) {
      out.push(makeIssue('ir', 'error', `${label} must be an array`, path, '$', { code: 'E1002' }));
      return;
    }
    for (let i = 0; i < node.members.length; i++) {
      const m = node.members[i];
      if (!isPlainObject(m) || (m.m !== 'assert' && m.m !== 'when')) {
        out.push(
          makeIssue(
            'ir',
            'error',
            `${label}[${i}] must be an 'assert' or 'when' IrMember`,
            `${path}[${i}]`,
            '$',
            { code: 'E1002' },
          ),
        );
        return;
      }
    }
    decl = {
      d: 'type',
      name: '__CheckMembers',
      type: { k: 'record', members: node.members as IrMember[], open: true },
    };
  } else if (node.kind === 'type') {
    decl = { d: 'type', name: '__CheckType', type: node.type as IrType };
  } else {
    decl = { d: 'const', name: '__check_expr', expr: node.expr as IrExpr };
  }

  const diags = validateIrEnvelope(
    {
      ir_version: IR_VERSION,
      entry: '__validate__',
      modules: [{ id: '__validate__', declarations: [...declsContext, decl] }],
      extensions: [],
    },
    '<transition-ir>',
  );
  for (const d of diags) {
    out.push(
      makeIssue('ir', 'error', `${label}: ${d.message}`, path, '$', {
        code: d.code === 'E1003' ? 'E1003' : 'E1002',
      }),
    );
  }
}

function validateScalarShape(raw: unknown, path: string, out: TransitionIssue[]): void {
  if (!isPlainObject(raw) || typeof raw.k !== 'string') {
    out.push(
      makeIssue('ir', 'error', 'tag_value must be an IrScalar', path, '$', { code: 'E1002' }),
    );
    return;
  }
  const ok =
    raw.k === 'null' ||
    (raw.k === 'bool' && typeof raw.v === 'boolean') ||
    ((raw.k === 'int' || raw.k === 'float' || raw.k === 'string') && typeof raw.v === 'string');
  if (!ok) {
    out.push(
      makeIssue('ir', 'error', 'malformed tag_value IrScalar', path, '$', { code: 'E1002' }),
    );
  }
}

function validateElseTailShape(
  raw: unknown,
  path: string,
  declsContext: IrDecl[],
  out: TransitionIssue[],
): void {
  if (!isPlainObject(raw) || (raw.t !== 'inline' && raw.t !== 'ref')) {
    out.push(
      makeIssue('ir', 'error', 'tail must be inline or ref IrElseTail', path, '$', {
        code: 'E1002',
      }),
    );
    return;
  }
  if (raw.t === 'inline') {
    if (
      (raw.severity !== 'error' && raw.severity !== 'warn' && raw.severity !== 'info') ||
      !Array.isArray(raw.template)
    ) {
      out.push(makeIssue('ir', 'error', 'malformed inline tail', path, '$', { code: 'E1002' }));
    }
    return;
  }
  if (typeof raw.name !== 'string' || !Array.isArray(raw.args)) {
    out.push(makeIssue('ir', 'error', 'malformed ref tail', path, '$', { code: 'E1002' }));
    return;
  }
  for (let i = 0; i < raw.args.length; i++) {
    validateIrSubnode(
      { kind: 'expr', expr: raw.args[i] },
      `${path}.args[${i}]`,
      declsContext,
      out,
      `tail.args[${i}]`,
    );
  }
}

function validateFrameShape(
  raw: unknown,
  path: string,
  declsContext: IrDecl[],
  out: TransitionIssue[],
): void {
  if (!isPlainObject(raw)) {
    out.push(makeIssue('ir', 'error', 'frame must be an object', path, '$', { code: 'E1002' }));
    return;
  }
  if (raw.default !== 'preserve_unmentioned' && raw.default !== 'allow_all') {
    out.push(
      makeIssue(
        'ir',
        'error',
        `frame.default must be 'preserve_unmentioned' or 'allow_all'`,
        `${path}.default`,
        '$',
        { code: 'E1002' },
      ),
    );
  }
  if (raw.mutable_entities !== undefined) {
    if (!Array.isArray(raw.mutable_entities)) {
      out.push(
        makeIssue(
          'ir',
          'error',
          'frame.mutable_entities must be an array',
          `${path}.mutable_entities`,
          '$',
          {
            code: 'E1002',
          },
        ),
      );
    } else {
      for (let i = 0; i < raw.mutable_entities.length; i++) {
        const rule = raw.mutable_entities[i];
        if (!isPlainObject(rule) || typeof rule.type !== 'string' || rule.type.length === 0) {
          out.push(
            makeIssue(
              'ir',
              'error',
              `frame.mutable_entities[${i}].type must be a non-empty string`,
              `${path}.mutable_entities[${i}]`,
              '$',
              { code: 'E1002' },
            ),
          );
          continue;
        }
        if (
          rule.fields !== undefined &&
          (!Array.isArray(rule.fields) || rule.fields.some((f) => typeof f !== 'string'))
        ) {
          out.push(
            makeIssue(
              'ir',
              'error',
              `frame.mutable_entities[${i}].fields must be string[]`,
              `${path}.mutable_entities[${i}].fields`,
              '$',
              { code: 'E1002' },
            ),
          );
        }
        if (rule.keys_expr !== undefined) {
          validateIrSubnode(
            { kind: 'expr', expr: rule.keys_expr },
            `${path}.mutable_entities[${i}].keys_expr`,
            declsContext,
            out,
            `mutable_entities[${i}].keys_expr`,
          );
        }
      }
    }
  }
  for (const listField of ['allow_add', 'forbid_add', 'allow_remove', 'forbid_remove'] as const) {
    const val = raw[listField];
    if (val !== undefined && (!Array.isArray(val) || val.some((x) => typeof x !== 'string'))) {
      out.push(
        makeIssue(
          'ir',
          'error',
          `frame.${listField} must be string[]`,
          `${path}.${listField}`,
          '$',
          {
            code: 'E1002',
          },
        ),
      );
    }
  }
}

export function validateTransitionIr(
  envelope: unknown,
  options?: { allowExtensions?: string[] },
): TransitionIssue[] {
  const issues: TransitionIssue[] = [];
  if (!isPlainObject(envelope)) {
    issues.push(
      makeIssue('ir', 'error', 'transition IR envelope must be a JSON object', '$', '$', {
        code: 'E1001',
      }),
    );
    return sortTransitionIssues(issues);
  }
  if (envelope.transition_ir_version !== TRANSITION_IR_VERSION) {
    issues.push(
      makeIssue(
        'ir',
        'error',
        `unsupported or missing transition_ir_version: ${JSON.stringify(envelope.transition_ir_version)}`,
        '$.transition_ir_version',
        '$',
        { code: 'E1001' },
      ),
    );
  }
  if (typeof envelope.name !== 'string' || envelope.name.length === 0) {
    issues.push(
      makeIssue('ir', 'error', 'envelope.name must be a non-empty string', '$.name', '$', {
        code: 'E1002',
      }),
    );
  }
  if (typeof envelope.state_type !== 'string' || envelope.state_type.length === 0) {
    issues.push(
      makeIssue(
        'ir',
        'error',
        'envelope.state_type must be a non-empty string',
        '$.state_type',
        '$',
        {
          code: 'E1002',
        },
      ),
    );
  }

  const allowedExt = new Set(options?.allowExtensions ?? []);
  if (!Array.isArray(envelope.extensions)) {
    issues.push(
      makeIssue('ir', 'error', 'extensions must be an array', '$.extensions', '$', {
        code: 'E1002',
      }),
    );
  } else {
    for (let i = 0; i < envelope.extensions.length; i++) {
      const ext = envelope.extensions[i];
      if (typeof ext !== 'string') {
        issues.push(
          makeIssue('ir', 'error', 'extension entry must be a string', `$.extensions[${i}]`, '$', {
            code: 'E1002',
          }),
        );
      } else if (!allowedExt.has(ext)) {
        issues.push(
          makeIssue(
            'ir',
            'error',
            `unsupported transition IR extension '${ext}'`,
            `$.extensions[${i}]`,
            '$',
            { code: 'E1003' },
          ),
        );
      }
    }
  }

  const validateNestedIr = (rawEnv: unknown, fieldPath: string): void => {
    if (!isPlainObject(rawEnv)) {
      issues.push(
        makeIssue('ir', 'error', `${fieldPath} must be an IrEnvelope`, fieldPath, '$', {
          code: 'E1002',
        }),
      );
      return;
    }
    if (Array.isArray(rawEnv.extensions)) {
      for (const ext of rawEnv.extensions) {
        if (typeof ext === 'string' && !allowedExt.has(ext)) {
          issues.push(
            makeIssue(
              'ir',
              'error',
              `${fieldPath}: unsupported IR extension '${ext}'`,
              fieldPath,
              '$',
              {
                code: 'E1003',
              },
            ),
          );
        }
      }
    }
    const envForCheck =
      allowedExt.size > 0 && Array.isArray(rawEnv.extensions)
        ? {
            ...rawEnv,
            extensions: rawEnv.extensions.filter(
              (e) => typeof e === 'string' && !allowedExt.has(e),
            ),
          }
        : rawEnv;
    for (const d of validateIrEnvelope(envForCheck, fieldPath)) {
      issues.push(
        makeIssue('ir', 'error', `${fieldPath}: ${d.message}`, fieldPath, '$', {
          code: d.code === 'E1003' ? 'E1003' : d.code === 'E1001' ? 'E1001' : 'E1002',
        }),
      );
    }
  };

  validateNestedIr(envelope.state_model, '$.state_model');
  if (envelope.event_model !== undefined) {
    validateNestedIr(envelope.event_model, '$.event_model');
  }

  const stateDecls = collectEnvelopeEntryDecls(envelope.state_model);
  const eventDecls = collectEnvelopeEntryDecls(envelope.event_model);
  const diagDecls = Array.isArray(envelope.diagnostics) ? (envelope.diagnostics as IrDecl[]) : [];

  if (!Array.isArray(envelope.diagnostics)) {
    issues.push(
      makeIssue('ir', 'error', 'diagnostics must be an array', '$.diagnostics', '$', {
        code: 'E1002',
      }),
    );
  } else {
    const diagErrs = validateIrEnvelope(
      {
        ir_version: IR_VERSION,
        entry: '__diag__',
        modules: [{ id: '__diag__', declarations: diagDecls }],
        extensions: [],
      },
      '<diagnostics>',
    );
    for (const d of diagErrs) {
      issues.push(
        makeIssue('ir', 'error', `diagnostics: ${d.message}`, '$.diagnostics', '$', {
          code: d.code === 'E1003' ? 'E1003' : 'E1002',
        }),
      );
    }
  }

  const declsContext = sharedDeclsForValidation(stateDecls, eventDecls, diagDecls);

  // Identities
  if (!Array.isArray(envelope.identities)) {
    issues.push(
      makeIssue('ir', 'error', 'identities must be an array', '$.identities', '$', {
        code: 'E1002',
      }),
    );
  } else {
    for (let i = 0; i < envelope.identities.length; i++) {
      const id = envelope.identities[i];
      const p = `$.identities[${i}]`;
      if (!isPlainObject(id)) {
        issues.push(makeIssue('ir', 'error', `${p} must be an object`, p, '$', { code: 'E1002' }));
        continue;
      }
      if (typeof id.type !== 'string' || id.type.length === 0) {
        issues.push(
          makeIssue('ir', 'error', `${p}.type must be a non-empty string`, `${p}.type`, '$', {
            code: 'E1002',
          }),
        );
      }
      if (
        !Array.isArray(id.key) ||
        id.key.length === 0 ||
        id.key.some((k) => typeof k !== 'string' || k.length === 0)
      ) {
        issues.push(
          makeIssue('ir', 'error', `${p}.key must be a non-empty string[]`, `${p}.key`, '$', {
            code: 'E1002',
          }),
        );
      }
      if (id.scope !== 'universe' && id.scope !== 'parent') {
        issues.push(
          makeIssue('ir', 'error', `${p}.scope must be 'universe' or 'parent'`, `${p}.scope`, '$', {
            code: 'E1002',
          }),
        );
      }
      if (id.separator !== undefined && typeof id.separator !== 'string') {
        issues.push(
          makeIssue('ir', 'error', `${p}.separator must be a string`, `${p}.separator`, '$', {
            code: 'E1002',
          }),
        );
      }
    }
  }

  // Entity invariants
  if (!Array.isArray(envelope.entity_invariants)) {
    issues.push(
      makeIssue('ir', 'error', 'entity_invariants must be an array', '$.entity_invariants', '$', {
        code: 'E1002',
      }),
    );
  } else {
    for (let i = 0; i < envelope.entity_invariants.length; i++) {
      const ei = envelope.entity_invariants[i];
      const p = `$.entity_invariants[${i}]`;
      if (!isPlainObject(ei)) {
        issues.push(makeIssue('ir', 'error', `${p} must be an object`, p, '$', { code: 'E1002' }));
        continue;
      }
      if (typeof ei.name !== 'string' || ei.name.length === 0) {
        issues.push(
          makeIssue('ir', 'error', `${p}.name must be a non-empty string`, `${p}.name`, '$', {
            code: 'E1002',
          }),
        );
      }
      if (typeof ei.type !== 'string' || ei.type.length === 0) {
        issues.push(
          makeIssue('ir', 'error', `${p}.type must be a non-empty string`, `${p}.type`, '$', {
            code: 'E1002',
          }),
        );
      }
      if (ei.kind === 'immutable') {
        if (
          !Array.isArray(ei.fields) ||
          ei.fields.length === 0 ||
          ei.fields.some((f) => typeof f !== 'string' || f.length === 0)
        ) {
          issues.push(
            makeIssue(
              'ir',
              'error',
              `${p}.fields must be a non-empty string[]`,
              `${p}.fields`,
              '$',
              { code: 'E1002' },
            ),
          );
        }
      } else if (ei.kind === 'monotonic') {
        if (typeof ei.field !== 'string' || ei.field.length === 0) {
          issues.push(
            makeIssue('ir', 'error', `${p}.field must be a non-empty string`, `${p}.field`, '$', {
              code: 'E1002',
            }),
          );
        }
        if (
          ei.direction !== 'non_decreasing' &&
          ei.direction !== 'strictly_increasing' &&
          ei.direction !== 'non_increasing' &&
          ei.direction !== 'strictly_decreasing'
        ) {
          issues.push(
            makeIssue(
              'ir',
              'error',
              `${p}.direction must be non_decreasing | strictly_increasing | non_increasing | strictly_decreasing`,
              `${p}.direction`,
              '$',
              { code: 'E1002' },
            ),
          );
        }
      } else if (ei.kind === 'on_matched' || ei.kind === 'on_added' || ei.kind === 'on_removed') {
        if (ei.cond === undefined) {
          issues.push(
            makeIssue('ir', 'error', `${p}.cond is required`, `${p}.cond`, '$', { code: 'E1002' }),
          );
        } else {
          validateIrSubnode(
            { kind: 'expr', expr: ei.cond },
            `${p}.cond`,
            declsContext,
            issues,
            `${p}.cond`,
          );
        }
      } else {
        issues.push(
          makeIssue(
            'ir',
            'error',
            `${p}.kind must be immutable | monotonic | on_matched | on_added | on_removed`,
            `${p}.kind`,
            '$',
            { code: 'E1002' },
          ),
        );
      }
      if (
        ei.severity !== undefined &&
        ei.severity !== 'error' &&
        ei.severity !== 'warn' &&
        ei.severity !== 'info'
      ) {
        issues.push(
          makeIssue(
            'ir',
            'error',
            `${p}.severity must be error | warn | info`,
            `${p}.severity`,
            '$',
            { code: 'E1002' },
          ),
        );
      }
      if (ei.tail !== undefined) {
        validateElseTailShape(ei.tail, `${p}.tail`, declsContext, issues);
      }
    }
  }

  // State invariants
  validateIrSubnode(
    { kind: 'members', members: envelope.state_invariants },
    '$.state_invariants',
    declsContext,
    issues,
    'state_invariants',
  );

  // Transitions
  if (!Array.isArray(envelope.transitions)) {
    issues.push(
      makeIssue('ir', 'error', 'transitions must be an array', '$.transitions', '$', {
        code: 'E1002',
      }),
    );
  } else {
    const names = new Set<string>();
    for (let i = 0; i < envelope.transitions.length; i++) {
      const tr = envelope.transitions[i];
      const p = `$.transitions[${i}]`;
      if (!isPlainObject(tr)) {
        issues.push(makeIssue('ir', 'error', `${p} must be an object`, p, '$', { code: 'E1002' }));
        continue;
      }
      if (typeof tr.name !== 'string' || tr.name.length === 0) {
        issues.push(
          makeIssue('ir', 'error', `${p}.name must be a non-empty string`, `${p}.name`, '$', {
            code: 'E1002',
          }),
        );
      } else if (names.has(tr.name)) {
        issues.push(
          makeIssue('ir', 'error', `duplicate transition name '${tr.name}'`, `${p}.name`, '$', {
            code: 'E1002',
          }),
        );
      } else {
        names.add(tr.name);
      }

      if (tr.kind === 'function') {
        if (tr.compute === undefined) {
          issues.push(
            makeIssue(
              'ir',
              'error',
              `functional transition '${String(tr.name)}' requires compute`,
              `${p}.compute`,
              '$',
              {
                code: 'E1002',
              },
            ),
          );
        } else {
          validateIrSubnode(
            { kind: 'expr', expr: tr.compute },
            `${p}.compute`,
            declsContext,
            issues,
            `${p}.compute`,
          );
        }
      } else if (tr.kind === 'relation') {
        if (tr.compute !== undefined) {
          issues.push(
            makeIssue(
              'ir',
              'error',
              `relational transition '${String(tr.name)}' must not define compute`,
              `${p}.compute`,
              '$',
              { code: 'E1002' },
            ),
          );
        }
      } else {
        issues.push(
          makeIssue('ir', 'error', `${p}.kind must be 'function' or 'relation'`, `${p}.kind`, '$', {
            code: 'E1002',
          }),
        );
      }

      if (tr.tag_field !== undefined && typeof tr.tag_field !== 'string') {
        issues.push(
          makeIssue('ir', 'error', `${p}.tag_field must be a string`, `${p}.tag_field`, '$', {
            code: 'E1002',
          }),
        );
      }
      if (tr.tag_value !== undefined) {
        validateScalarShape(tr.tag_value, `${p}.tag_value`, issues);
      }
      if (tr.event_type !== undefined) {
        validateIrSubnode(
          { kind: 'type', type: tr.event_type },
          `${p}.event_type`,
          declsContext,
          issues,
          `${p}.event_type`,
        );
      }
      validateIrSubnode(
        { kind: 'members', members: tr.preconditions },
        `${p}.preconditions`,
        declsContext,
        issues,
        `${p}.preconditions`,
      );
      if (tr.frame !== undefined) {
        validateFrameShape(tr.frame, `${p}.frame`, declsContext, issues);
      }
      validateIrSubnode(
        { kind: 'members', members: tr.postconditions },
        `${p}.postconditions`,
        declsContext,
        issues,
        `${p}.postconditions`,
      );
    }
  }

  return sortTransitionIssues(issues);
}

export function parseTransitionIr(
  jsonText: string,
  options?: { allowExtensions?: string[] },
): TransitionParseResult {
  let raw: unknown;
  try {
    raw = JSON.parse(jsonText);
  } catch {
    return {
      ok: false,
      diagnostics: [
        makeIssue('ir', 'error', 'invalid transition IR JSON', '$', '$', { code: 'E1001' }),
      ],
    };
  }
  const diagnostics = validateTransitionIr(raw, options);
  if (hasErrorIssues(diagnostics)) {
    return { ok: false, diagnostics };
  }
  const env = raw as TransitionIrEnvelope;
  const parsedState = parseIr(JSON.stringify(env.state_model), '<state_model>');
  if (!parsedState.ok || !parsedState.envelope) {
    return {
      ok: false,
      diagnostics: parsedState.diagnostics.map((d) =>
        coreDiagToPhaseIssue(d, 'ir', undefined, undefined),
      ),
    };
  }
  let eventEnv: IrEnvelope | undefined;
  if (env.event_model) {
    const parsedEvent = parseIr(JSON.stringify(env.event_model), '<event_model>');
    if (!parsedEvent.ok || !parsedEvent.envelope) {
      return {
        ok: false,
        diagnostics: parsedEvent.diagnostics.map((d) =>
          coreDiagToPhaseIssue(d, 'ir', undefined, undefined),
        ),
      };
    }
    eventEnv = parsedEvent.envelope;
  }
  return {
    ok: true,
    envelope: canonicalizeTransitionEnvelope({
      ...env,
      state_model: parsedState.envelope,
      ...(eventEnv ? { event_model: eventEnv } : {}),
    }),
    diagnostics,
  };
}

// ---------------- IrType & CoreValue lossless marshalling ----------------

function flattenMembers(
  members: IrMember[],
  into: Map<string, { kind: IrMember['m']; type?: IrType }>,
): void {
  for (const mem of members) {
    if (mem.m === 'when') {
      flattenMembers(mem.body, into);
    } else if (
      mem.m === 'required' ||
      mem.m === 'optional' ||
      mem.m === 'defaulted' ||
      mem.m === 'derived' ||
      mem.m === 'hidden'
    ) {
      if (!into.has(mem.name)) into.set(mem.name, { kind: mem.m, type: mem.type });
    }
  }
}

function collectRecordMembersFromIrType(
  ty: IrType,
  types: Map<string, IrType>,
  seen: Set<string> = new Set(),
): {
  found: boolean;
  members: Map<string, { kind: IrMember['m']; type?: IrType }>;
  open: boolean;
} {
  if (ty.k === 'named') {
    if (ty.name === 'ref' || ty.name === 'quantity') {
      return { found: false, members: new Map(), open: false };
    }
    if (seen.has(ty.name)) return { found: false, members: new Map(), open: false };
    const nextSeen = new Set(seen);
    nextSeen.add(ty.name);
    const target = types.get(ty.name);
    const base = target
      ? collectRecordMembersFromIrType(target, types, nextSeen)
      : {
          found: false,
          members: new Map<string, { kind: IrMember['m']; type?: IrType }>(),
          open: false,
        };
    if (ty.ext) {
      const extInfo = collectRecordMembersFromIrType(ty.ext, types, nextSeen);
      if (extInfo.found) {
        const merged = new Map(base.members);
        for (const [k, v] of extInfo.members) merged.set(k, v);
        return { found: true, members: merged, open: base.open || extInfo.open };
      }
    }
    return base;
  }
  if (ty.k === 'record') {
    const members = new Map<string, { kind: IrMember['m']; type?: IrType }>();
    flattenMembers(ty.members, members);
    return { found: true, members, open: ty.open };
  }
  if (ty.k === 'isect') {
    const merged = new Map<string, { kind: IrMember['m']; type?: IrType }>();
    let found = false;
    let open = false;
    for (const arm of ty.arms) {
      const r = collectRecordMembersFromIrType(arm, types, seen);
      if (r.found) {
        found = true;
        open = open || r.open;
        for (const [k, v] of r.members) merged.set(k, v);
      }
    }
    return { found, members: merged, open };
  }
  return { found: false, members: new Map(), open: false };
}

function resolveBaseIrType(
  ty: IrType,
  types: Map<string, IrType>,
  seen: Set<string> = new Set(),
): IrType | undefined {
  if (ty.k === 'named') {
    if (ty.name === 'ref' || ty.name === 'quantity') return ty;
    if (seen.has(ty.name)) return ty;
    const target = types.get(ty.name);
    if (!target) return ty;
    const ns = new Set(seen);
    ns.add(ty.name);
    return resolveBaseIrType(target, types, ns);
  }
  return ty;
}

function isNullIr(ty: IrType, types: Map<string, IrType>, seen = new Set<string>()): boolean {
  if (ty.k === 'prim') return ty.name === 'null';
  if (ty.k === 'lit') return ty.value.k === 'null';
  if (ty.k === 'named' && !seen.has(ty.name)) {
    const t = types.get(ty.name);
    if (t) {
      const ns = new Set(seen);
      ns.add(ty.name);
      return isNullIr(t, types, ns);
    }
  }
  if (ty.k === 'union') return ty.arms.some((a) => isNullIr(a, types, seen));
  return false;
}

function isIntLikeIr(ty: IrType, types: Map<string, IrType>, seen = new Set<string>()): boolean {
  if (ty.k === 'prim') return ty.name === 'int' || ty.name === 'uint';
  if (ty.k === 'lit') return ty.value.k === 'int';
  if (ty.k === 'range') return ty.lo.k === 'int' || ty.hi.k === 'int';
  if (ty.k === 'named') {
    if (ty.name === 'int' || ty.name === 'uint') return true;
    if (!seen.has(ty.name)) {
      const t = types.get(ty.name);
      if (t) {
        const ns = new Set(seen);
        ns.add(ty.name);
        return isIntLikeIr(t, types, ns);
      }
    }
  }
  if (ty.k === 'union') return ty.arms.some((a) => isIntLikeIr(a, types, seen));
  return false;
}

function isFloatLikeIr(ty: IrType, types: Map<string, IrType>, seen = new Set<string>()): boolean {
  if (ty.k === 'prim') return ty.name === 'float';
  if (ty.k === 'lit') return ty.value.k === 'float';
  if (ty.k === 'range') return ty.lo.k === 'float' || ty.hi.k === 'float';
  if (ty.k === 'named') {
    if (ty.name === 'float') return true;
    if (!seen.has(ty.name)) {
      const t = types.get(ty.name);
      if (t) {
        const ns = new Set(seen);
        ns.add(ty.name);
        return isFloatLikeIr(t, types, ns);
      }
    }
  }
  if (ty.k === 'union') return ty.arms.some((a) => isFloatLikeIr(a, types, seen));
  return false;
}

function isStringLikeIr(ty: IrType, types: Map<string, IrType>, seen = new Set<string>()): boolean {
  if (ty.k === 'prim') return ty.name === 'string';
  if (ty.k === 'lit') return ty.value.k === 'string';
  if (ty.k === 'pattern') return true;
  if (ty.k === 'named') {
    if (ty.name === 'ref' || ty.name === 'string') return true;
    if (!seen.has(ty.name)) {
      const t = types.get(ty.name);
      if (t) {
        const ns = new Set(seen);
        ns.add(ty.name);
        return isStringLikeIr(t, types, ns);
      }
    }
  }
  if (ty.k === 'union') return ty.arms.some((a) => isStringLikeIr(a, types, seen));
  return false;
}

function isPrimIr(
  ty: IrType,
  name: string,
  types: Map<string, IrType>,
  seen = new Set<string>(),
): boolean {
  if (ty.k === 'prim') return ty.name === name;
  if (ty.k === 'lit') return ty.value.k === name;
  if (ty.k === 'named') {
    if (ty.name === name) return true;
    if (!seen.has(ty.name)) {
      const t = types.get(ty.name);
      if (t) {
        const ns = new Set(seen);
        ns.add(ty.name);
        return isPrimIr(t, name, types, ns);
      }
    }
  }
  return false;
}

function isArrayIr(ty: IrType, types: Map<string, IrType>, seen = new Set<string>()): boolean {
  if (ty.k === 'array') return true;
  if (ty.k === 'named' && !seen.has(ty.name)) {
    const t = types.get(ty.name);
    if (t) {
      const ns = new Set(seen);
      ns.add(ty.name);
      return isArrayIr(t, types, ns);
    }
  }
  return false;
}

function matchesRecordOrMapArm(
  obj: Record<string, unknown>,
  arm: IrType,
  types: Map<string, IrType>,
): boolean {
  const base = resolveBaseIrType(arm, types);
  if (!base) return false;
  if (base.k === 'map') return true;
  const info = collectRecordMembersFromIrType(arm, types);
  if (!info.found) return false;
  for (const [k, m] of info.members) {
    if (m.kind === 'required' && m.type) {
      const r = resolveBaseIrType(m.type, types);
      if (r?.k === 'lit') {
        const exp =
          r.value.k === 'null'
            ? null
            : r.value.k === 'bool'
              ? r.value.v
              : r.value.k === 'string'
                ? r.value.v
                : r.value.k === 'int'
                  ? BigInt(r.value.v)
                  : Number(r.value.v);
        const actual = obj[k];
        if (typeof exp === 'bigint') {
          if (typeof actual === 'bigint') {
            if (actual !== exp) return false;
          } else if (typeof actual === 'number') {
            if (!Number.isInteger(actual) || BigInt(actual) !== exp) return false;
          } else {
            return false;
          }
        } else if (actual !== exp) {
          return false;
        }
      }
      if (!(k in obj)) return false;
    }
  }
  return true;
}

function unwrapUnionForValue(
  val: unknown,
  ty: IrType,
  types: Map<string, IrType>,
  seen: Set<string> = new Set(),
): IrType | undefined {
  if (ty.k === 'named') {
    if (ty.name === 'ref' || ty.name === 'quantity') return ty;
    if (seen.has(ty.name)) return ty;
    const target = types.get(ty.name);
    if (!target) return ty;
    if (ty.ext && isPlainObject(val)) return ty;
    const ns = new Set(seen);
    ns.add(ty.name);
    return unwrapUnionForValue(val, target, types, ns);
  }
  if (ty.k !== 'union') return ty;
  for (const arm of ty.arms) {
    if (val === null && isNullIr(arm, types)) return arm;
    if (typeof val === 'boolean' && isPrimIr(arm, 'bool', types)) return arm;
    if (typeof val === 'string' && isStringLikeIr(arm, types)) return arm;
    if (typeof val === 'number' && (isIntLikeIr(arm, types) || isFloatLikeIr(arm, types)))
      return arm;
    if (typeof val === 'bigint' && isIntLikeIr(arm, types)) return arm;
    if (Array.isArray(val) && isArrayIr(arm, types)) return arm;
    if (isPlainObject(val) && matchesRecordOrMapArm(val, arm, types)) return arm;
  }
  return undefined;
}

function unwrapArrayElemIr(ty: IrType | undefined, types: Map<string, IrType>): IrType | undefined {
  if (!ty) return undefined;
  if (ty.k === 'array') return ty.elem;
  if (ty.k === 'named' && ty.name !== 'ref' && ty.name !== 'quantity') {
    return unwrapArrayElemIr(types.get(ty.name), types);
  }
  if (ty.k === 'union') {
    for (const arm of ty.arms) {
      const r = unwrapArrayElemIr(arm, types);
      if (r) return r;
    }
  }
  return undefined;
}

function unwrapMapValIr(ty: IrType | undefined, types: Map<string, IrType>): IrType | undefined {
  if (!ty) return undefined;
  if (ty.k === 'map') return ty.val;
  if (ty.k === 'named' && ty.name !== 'ref' && ty.name !== 'quantity') {
    return unwrapMapValIr(types.get(ty.name), types);
  }
  if (ty.k === 'union') {
    for (const arm of ty.arms) {
      const r = unwrapMapValIr(arm, types);
      if (r) return r;
    }
  }
  return undefined;
}

function irJsToCoreValue(
  val: unknown,
  ty: IrType | undefined,
  types: Map<string, IrType>,
): CoreValue {
  if (val === null) return cv.null();
  if (typeof val === 'boolean') return cv.bool(val);
  if (typeof val === 'bigint') return cv.int(val);
  if (typeof val === 'number') {
    if (!Number.isFinite(val)) return cv.float(0);
    if (ty && Number.isInteger(val) && isIntLikeIr(ty, types)) {
      if (Number.isSafeInteger(val)) return cv.int(BigInt(val));
      const str = String(val);
      if (/^-?\d+$/.test(str)) return cv.int(BigInt(str));
    }
    return cv.float(Object.is(val, -0) ? 0 : val);
  }
  if (typeof val === 'string') return cv.str(val);
  if (Array.isArray(val)) {
    const resolved = ty ? (unwrapUnionForValue(val, ty, types) ?? ty) : undefined;
    const elemTy = unwrapArrayElemIr(resolved, types);
    return cv.arr(val.map((item) => irJsToCoreValue(item, elemTy, types)));
  }
  if (typeof val === 'object') {
    const obj = val as Record<string, unknown>;
    const resolved = ty ? (unwrapUnionForValue(val, ty, types) ?? ty) : undefined;
    const mapValTy = resolved ? unwrapMapValIr(resolved, types) : undefined;
    const recInfo = resolved
      ? collectRecordMembersFromIrType(resolved, types)
      : {
          found: false,
          members: new Map<string, { kind: IrMember['m']; type?: IrType }>(),
          open: false,
        };
    const entries: [string, CoreValue][] = [];
    for (const [k, v] of Object.entries(obj)) {
      if (v === undefined) continue;
      let fieldTy = mapValTy;
      if (!fieldTy && recInfo.found) fieldTy = recInfo.members.get(k)?.type;
      entries.push([k, irJsToCoreValue(v, fieldTy, types)]);
    }
    return cv.obj(entries);
  }
  throw new Error(`unsupported JS value in Decl state/event: ${typeof val}`);
}

function wildcardPathStr(segs: Seg[]): string {
  let out = '';
  segs.forEach((s, i) => {
    if (i === 0) {
      out += s === 'root' || s === '$' ? '$' : String(segText(s));
      return;
    }
    if (typeof s === 'number' || typeof s === 'object') out += '[*]';
    else if (dotSpellable(s)) out += `.${s}`;
    else out += `[${JSON.stringify(s)}]`;
  });
  return out;
}

function irCoreValueToHost(
  val: CoreValue,
  ty: IrType | undefined,
  types: Map<string, IrType>,
  bigIntPaths: Set<string>,
  segs: Seg[],
  issues: TransitionIssue[],
  phase: TransitionPhase,
  scope: 'before' | 'after' | 'event' | undefined,
  strictJsSafeInt: boolean,
): unknown {
  switch (val.k) {
    case 'null':
      return null;
    case 'bool':
      return val.v;
    case 'string':
      return val.v;
    case 'float':
      return Object.is(val.v, -0) ? 0 : val.v;
    case 'int': {
      const p = pathStr(segs);
      const wp = wildcardPathStr(segs);
      if (bigIntPaths.has(wp) || bigIntPaths.has(p)) return val.v;
      if (val.v >= BigInt(Number.MIN_SAFE_INTEGER) && val.v <= BigInt(Number.MAX_SAFE_INTEGER)) {
        return Number(val.v);
      }
      if (!strictJsSafeInt) return val.v;
      issues.push(
        makeIssue(
          phase,
          'error',
          `integer ${val.v.toString()} exceeds safe JS number range (2^53 - 1); use Type.BigInt()`,
          scopePathFromDeclPath(scope, p),
          p,
          { code: 'E5008' },
        ),
      );
      return Number(val.v);
    }
    case 'array': {
      const elemTy = unwrapArrayElemIr(ty, types);
      return val.items.map((item, idx) =>
        irCoreValueToHost(
          item,
          elemTy,
          types,
          bigIntPaths,
          [...segs, idx],
          issues,
          phase,
          scope,
          strictJsSafeInt,
        ),
      );
    }
    case 'object': {
      const resolved = ty ? (resolveBaseIrType(ty, types) ?? ty) : undefined;
      const recInfo = ty
        ? collectRecordMembersFromIrType(ty, types)
        : {
            found: false,
            members: new Map<string, { kind: IrMember['m']; type?: IrType }>(),
            open: false,
          };
      const mapValTy = resolved ? unwrapMapValIr(resolved, types) : undefined;
      const out: Record<string, unknown> = {};
      for (const [k, v] of val.entries) {
        const fieldTy = mapValTy ?? recInfo.members.get(k)?.type;
        const childSeg = recInfo.found ? k : mapKey(k);
        out[k] = irCoreValueToHost(
          v,
          fieldTy,
          types,
          bigIntPaths,
          [...segs, childSeg],
          issues,
          phase,
          scope,
          strictJsSafeInt,
        );
      }
      return out;
    }
  }
}

function collectBigIntPaths(
  schema: TSchema<any, any, any>,
  schemasByName: Map<string, TSchema<any, any, any>> = new Map(),
  path: string = '$',
  out: Set<string> = new Set(),
  seen: Set<TSchema<any, any, any>> = new Set(),
): Set<string> {
  if (schema.meta.bigint) {
    out.add(path);
    return out;
  }
  if (seen.has(schema)) return out;
  const ns = new Set(seen);
  ns.add(schema);
  if (schema.meta.kind === 'nullable' && schema.meta.nullableInner) {
    collectBigIntPaths(schema.meta.nullableInner, schemasByName, path, out, ns);
  } else if (
    (schema.meta.kind === 'optional' ||
      schema.meta.kind === 'default' ||
      schema.meta.kind === 'refine') &&
    schema.meta.innerSchema
  ) {
    collectBigIntPaths(schema.meta.innerSchema, schemasByName, path, out, ns);
  } else if (schema.meta.kind === 'reftype') {
    const target =
      schema.meta.refTarget ??
      (schema.meta.refTargetName ? schemasByName.get(schema.meta.refTargetName) : undefined);
    if (target) collectBigIntPaths(target, schemasByName, path, out, ns);
  } else if (schema.meta.kind === 'array' && schema.meta.elemSchema) {
    collectBigIntPaths(schema.meta.elemSchema, schemasByName, `${path}[*]`, out, ns);
  } else if (schema.meta.kind === 'map' && schema.meta.valSchema) {
    collectBigIntPaths(schema.meta.valSchema, schemasByName, `${path}[*]`, out, ns);
  } else if (schema.meta.kind === 'object' && schema.meta.propSchemas) {
    for (const [k, p] of Object.entries(schema.meta.propSchemas)) {
      const child = dotSpellable(k) ? `${path}.${k}` : `${path}[${JSON.stringify(k)}]`;
      collectBigIntPaths(p, schemasByName, child, out, ns);
    }
    if (schema.meta.derivedTypes) {
      for (const [k, p] of Object.entries(schema.meta.derivedTypes)) {
        const child = dotSpellable(k) ? `${path}.${k}` : `${path}[${JSON.stringify(k)}]`;
        collectBigIntPaths(p, schemasByName, child, out, ns);
      }
    }
  } else if (schema.meta.kind === 'union' || schema.meta.kind === 'isect') {
    for (const arm of schema.meta.arms ?? []) {
      collectBigIntPaths(arm, schemasByName, path, out, ns);
    }
  } else if (!schema.meta.kind && schema.meta.name) {
    const target = schemasByName.get(schema.meta.name);
    if (target) collectBigIntPaths(target, schemasByName, path, out, ns);
  }
  return out;
}

// ---------------- Expression rewriting & dependency inspection ----------------

function rewriteStage3Expr(ex: IrExpr): IrExpr {
  switch (ex.e) {
    case 'lit':
    case 'quantity':
    case 'name':
    case 'ctx':
    case 'referrers':
    case 'pattern':
      return ex;
    case 'template':
      return {
        e: 'template',
        parts: ex.parts.map((p) =>
          p.k === 'expr' ? { k: 'expr', expr: rewriteStage3Expr(p.expr) } : p,
        ),
      };
    case 'obj':
      return {
        e: 'obj',
        entries: ex.entries.map((ent) =>
          ent.kind === 'kv'
            ? { kind: 'kv', key: ent.key, val: rewriteStage3Expr(ent.val) }
            : { kind: 'spread', expr: rewriteStage3Expr(ent.expr) },
        ),
      };
    case 'arr':
      return {
        e: 'arr',
        items: ex.items.map((it) => ({ spread: it.spread, expr: rewriteStage3Expr(it.expr) })),
      };
    case 'comp':
      return {
        e: 'comp',
        head: rewriteStage3Expr(ex.head),
        clauses: ex.clauses.map((c) => ({
          v: c.v,
          iter: rewriteStage3Expr(c.iter),
          filters: c.filters.map(rewriteStage3Expr),
        })),
      };
    case 'mapcomp':
      return {
        e: 'mapcomp',
        key: rewriteStage3Expr(ex.key),
        val: rewriteStage3Expr(ex.val),
        clauses: ex.clauses.map((c) => ({
          v: c.v,
          iter: rewriteStage3Expr(c.iter),
          filters: c.filters.map(rewriteStage3Expr),
        })),
      };
    case 'bin':
      return { e: 'bin', op: ex.op, l: rewriteStage3Expr(ex.l), r: rewriteStage3Expr(ex.r) };
    case 'un':
      return { e: 'un', op: ex.op, x: rewriteStage3Expr(ex.x) };
    case 'if':
      return {
        e: 'if',
        c: rewriteStage3Expr(ex.c),
        t: rewriteStage3Expr(ex.t),
        f: rewriteStage3Expr(ex.f),
      };
    case 'lambda':
      return { e: 'lambda', params: ex.params, body: rewriteStage3Expr(ex.body) };
    case 'call':
      return { e: 'call', fn: rewriteStage3Expr(ex.fn), args: ex.args.map(rewriteStage3Expr) };
    case 'member': {
      const inner = rewriteStage3Expr(ex.x);
      let name = ex.name;
      if (name.endsWith('$key')) name = `${name.slice(0, -4)}__key`;
      else if (name.endsWith('$keys')) name = `${name.slice(0, -5)}__keys`;
      return {
        e: 'member',
        x: inner,
        name,
        ...(ex.safe !== undefined ? { safe: ex.safe } : {}),
      };
    }
    case 'index':
      return { e: 'index', x: rewriteStage3Expr(ex.x), i: rewriteStage3Expr(ex.i) };
    case 'with':
      return { e: 'with', base: rewriteStage3Expr(ex.base), patch: rewriteStage3Expr(ex.patch) };
    case 'match':
      return {
        e: 'match',
        subject: rewriteStage3Expr(ex.subject),
        arms: ex.arms.map((a) => ({
          v: a.v,
          ...(a.type ? { type: a.type } : {}),
          body: rewriteStage3Expr(a.body),
        })),
      };
  }
}

function rewriteStage3Members(members: IrMember[]): IrMember[] {
  return members.map((mem): IrMember => {
    if (mem.m === 'assert') {
      return {
        m: 'assert',
        name: mem.name,
        cond: rewriteStage3Expr(mem.cond),
        ...(mem.tail
          ? {
              tail:
                mem.tail.t === 'inline'
                  ? {
                      t: 'inline',
                      severity: mem.tail.severity,
                      template: mem.tail.template.map((p) =>
                        p.k === 'expr' ? { k: 'expr', expr: rewriteStage3Expr(p.expr) } : p,
                      ),
                    }
                  : { t: 'ref', name: mem.tail.name, args: mem.tail.args.map(rewriteStage3Expr) },
            }
          : {}),
      };
    }
    if (mem.m === 'when') {
      return { m: 'when', cond: rewriteStage3Expr(mem.cond), body: rewriteStage3Members(mem.body) };
    }
    return mem;
  });
}

function collectExprFreeNames(ex: IrExpr, bound: Set<string>, out: Set<string>): void {
  switch (ex.e) {
    case 'lit':
    case 'quantity':
    case 'pattern':
      return;
    case 'referrers':
      out.add('$referrers');
      return;
    case 'ctx':
      out.add(ex.name);
      return;
    case 'name':
      if (!bound.has(ex.name)) out.add(ex.name);
      return;
    case 'template':
      for (const p of ex.parts) if (p.k === 'expr') collectExprFreeNames(p.expr, bound, out);
      return;
    case 'obj':
      for (const ent of ex.entries) {
        if (ent.kind === 'kv') collectExprFreeNames(ent.val, bound, out);
        else collectExprFreeNames(ent.expr, bound, out);
      }
      return;
    case 'arr':
      for (const it of ex.items) collectExprFreeNames(it.expr, bound, out);
      return;
    case 'comp':
    case 'mapcomp': {
      const b = new Set(bound);
      for (const cl of ex.clauses) {
        collectExprFreeNames(cl.iter, b, out);
        b.add(cl.v);
        for (const f of cl.filters) collectExprFreeNames(f, b, out);
      }
      if (ex.e === 'comp') collectExprFreeNames(ex.head, b, out);
      else {
        collectExprFreeNames(ex.key, b, out);
        collectExprFreeNames(ex.val, b, out);
      }
      return;
    }
    case 'bin':
      collectExprFreeNames(ex.l, bound, out);
      collectExprFreeNames(ex.r, bound, out);
      return;
    case 'un':
      collectExprFreeNames(ex.x, bound, out);
      return;
    case 'if':
      collectExprFreeNames(ex.c, bound, out);
      collectExprFreeNames(ex.t, bound, out);
      collectExprFreeNames(ex.f, bound, out);
      return;
    case 'lambda': {
      const b = new Set(bound);
      for (const p of ex.params) b.add(p);
      collectExprFreeNames(ex.body, b, out);
      return;
    }
    case 'call':
      collectExprFreeNames(ex.fn, bound, out);
      for (const a of ex.args) collectExprFreeNames(a, bound, out);
      return;
    case 'member':
      collectExprFreeNames(ex.x, bound, out);
      return;
    case 'index':
      collectExprFreeNames(ex.x, bound, out);
      collectExprFreeNames(ex.i, bound, out);
      return;
    case 'with':
      collectExprFreeNames(ex.base, bound, out);
      collectExprFreeNames(ex.patch, bound, out);
      return;
    case 'match':
      collectExprFreeNames(ex.subject, bound, out);
      for (const a of ex.arms) {
        const b = new Set(bound);
        b.add(a.v);
        collectExprFreeNames(a.body, b, out);
      }
      return;
  }
}

function membersFreeNames(members: IrMember[] | undefined): Set<string> {
  const out = new Set<string>();
  const walk = (list: IrMember[]): void => {
    for (const m of list) {
      if (m.m === 'assert') {
        collectExprFreeNames(m.cond, new Set(), out);
        if (m.tail?.t === 'inline') {
          for (const p of m.tail.template)
            if (p.k === 'expr') collectExprFreeNames(p.expr, new Set(), out);
        } else if (m.tail?.t === 'ref') {
          for (const a of m.tail.args) collectExprFreeNames(a, new Set(), out);
        }
      } else if (m.m === 'when') {
        collectExprFreeNames(m.cond, new Set(), out);
        walk(m.body);
      }
    }
  };
  if (members) walk(members);
  return out;
}

// ---------------- Persistent entity identity, scoping, & key formatting ----------------

type EntityIdSpecInternal = {
  type: string;
  keyFields: string[];
  scope: 'universe' | 'parent';
  separator: string;
  refDeps: Map<string, string>;
  scalarTagsNeeded: Map<string, boolean>;
};

type IndexedEntity = {
  type: string;
  key: string;
  localKey: string;
  segs: Seg[];
  path: string;
  scopeKey: string; // '__universe__' or parent canonical key / parent container path
  rawValue: CoreValue;
  ty: IrType;
};

type SnapshotEntityIndex = {
  byType: Map<string, Map<string, IndexedEntity>>;
  byPath: Map<string, IndexedEntity>;
  duplicates: TransitionIssue[];
};

function findRefTargetTypeName(
  ty: IrType,
  types: Map<string, IrType>,
  seen = new Set<string>(),
): string | undefined {
  if (ty.k === 'named') {
    if (ty.name === 'ref' && ty.args[0]) {
      const target = ty.args[0];
      if (target.k === 'named') return target.name;
      return undefined;
    }
    if (!seen.has(ty.name)) {
      const t = types.get(ty.name);
      if (t) {
        const ns = new Set(seen);
        ns.add(ty.name);
        return findRefTargetTypeName(t, types, ns);
      }
    }
  }
  return undefined;
}

function isEligibleKeyScalarIr(
  ty: IrType,
  types: Map<string, IrType>,
  seen = new Set<string>(),
): boolean {
  if (ty.k === 'prim')
    return ty.name === 'string' || ty.name === 'int' || ty.name === 'uint' || ty.name === 'bool';
  if (ty.k === 'lit')
    return ty.value.k === 'string' || ty.value.k === 'int' || ty.value.k === 'bool';
  if (ty.k === 'pattern') return true;
  if (ty.k === 'range') return ty.lo.k === 'int' || ty.hi.k === 'int';
  if (ty.k === 'union')
    return ty.arms.length > 0 && ty.arms.every((a) => isEligibleKeyScalarIr(a, types, seen));
  if (ty.k === 'named') {
    if (ty.name === 'ref' || ty.name === 'quantity') return false;
    if (ty.name === 'string' || ty.name === 'int' || ty.name === 'uint' || ty.name === 'bool')
      return true;
    if (seen.has(ty.name)) return false;
    const t = types.get(ty.name);
    if (!t) return false;
    const ns = new Set(seen);
    ns.add(ty.name);
    return isEligibleKeyScalarIr(t, types, ns);
  }
  return false;
}

function isUnionScalarKey(ty: IrType, types: Map<string, IrType>): boolean {
  const b = resolveBaseIrType(ty, types);
  if (!b || b.k !== 'union') return false;
  const kinds = new Set<string>();
  for (const a of b.arms) {
    if (isIntLikeIr(a, types)) kinds.add('int');
    else if (isStringLikeIr(a, types)) kinds.add('str');
    else if (isPrimIr(a, 'bool', types)) kinds.add('bool');
  }
  return kinds.size > 1;
}

function isNumericOrQuantityIr(ty: IrType, types: Map<string, IrType>): boolean {
  if (isIntLikeIr(ty, types) || isFloatLikeIr(ty, types)) return true;
  const base = resolveBaseIrType(ty, types);
  return base?.k === 'named' && base.name === 'quantity';
}

function validateAndOrderIdentities(
  identities: IrEntityIdentity[],
  types: Map<string, IrType>,
): { specs: Map<string, EntityIdSpecInternal>; topoOrder: string[]; issues: TransitionIssue[] } {
  const specs = new Map<string, EntityIdSpecInternal>();
  const issues: TransitionIssue[] = [];
  const declaredTypes = new Set(identities.map((id) => id.type));

  for (let i = 0; i < identities.length; i++) {
    const idSpec = identities[i];
    if (specs.has(idSpec.type)) {
      issues.push(
        makeIssue(
          'compile',
          'error',
          `duplicate identity declaration for type '${idSpec.type}'`,
          `$.identities[${i}]`,
          '$',
          { code: 'E4001' },
        ),
      );
      continue;
    }
    const targetTy = types.get(idSpec.type);
    const recInfo = targetTy
      ? collectRecordMembersFromIrType(targetTy, types)
      : {
          found: false,
          members: new Map<string, { kind: IrMember['m']; type?: IrType }>(),
          open: false,
        };
    if (!targetTy || !recInfo.found) {
      issues.push(
        makeIssue(
          'compile',
          'error',
          `identity target '${idSpec.type}' must name a record type in state_model`,
          `$.identities[${i}].type`,
          '$',
          { code: 'E4001' },
        ),
      );
      continue;
    }

    const refDeps = new Map<string, string>();
    const scalarTagsNeeded = new Map<string, boolean>();
    let valid = true;

    for (const kf of idSpec.key) {
      const mem = recInfo.members.get(kf);
      if (!mem) {
        issues.push(
          makeIssue(
            'compile',
            'error',
            `identity key field '${kf}' does not exist on '${idSpec.type}'`,
            `$.identities[${i}].key`,
            '$',
            { code: 'E4001' },
          ),
        );
        valid = false;
        continue;
      }
      if (mem.kind !== 'required' && mem.kind !== 'defaulted' && mem.kind !== 'derived') {
        issues.push(
          makeIssue(
            'compile',
            'error',
            `identity key field '${idSpec.type}.${kf}' cannot be ${mem.kind}`,
            `$.identities[${i}].key`,
            '$',
            { code: 'E4001' },
          ),
        );
        valid = false;
        continue;
      }
      if (!mem.type) {
        issues.push(
          makeIssue(
            'compile',
            'error',
            `identity key field '${idSpec.type}.${kf}' must have an explicit scalar or ref type`,
            `$.identities[${i}].key`,
            '$',
            { code: 'E4001' },
          ),
        );
        valid = false;
        continue;
      }
      const refTarget = findRefTargetTypeName(mem.type, types);
      if (refTarget) {
        if (!declaredTypes.has(refTarget)) {
          issues.push(
            makeIssue(
              'compile',
              'error',
              `identity key ref '${idSpec.type}.${kf}' targets '${refTarget}' which has no declared identity`,
              `$.identities[${i}].key`,
              '$',
              { code: 'E4001' },
            ),
          );
          valid = false;
        } else {
          refDeps.set(kf, refTarget);
        }
      } else if (!isEligibleKeyScalarIr(mem.type, types)) {
        issues.push(
          makeIssue(
            'compile',
            'error',
            `identity key field '${idSpec.type}.${kf}' must be a non-float, non-nullable scalar or ref to a keyed entity`,
            `$.identities[${i}].key`,
            '$',
            { code: 'E4001' },
          ),
        );
        valid = false;
      } else {
        scalarTagsNeeded.set(kf, isUnionScalarKey(mem.type, types));
      }
    }

    if (valid) {
      specs.set(idSpec.type, {
        type: idSpec.type,
        keyFields: [...idSpec.key],
        scope: idSpec.scope,
        separator: idSpec.separator ?? '/',
        refDeps,
        scalarTagsNeeded,
      });
    }
  }

  // Topological sort + key-ref cycle detection
  const visit = new Map<string, 0 | 1 | 2>();
  const topoOrder: string[] = [];
  const dfs = (name: string): boolean => {
    const s = visit.get(name) ?? 0;
    if (s === 2) return true;
    if (s === 1) return false;
    visit.set(name, 1);
    const spec = specs.get(name);
    if (spec) {
      for (const dep of spec.refDeps.values()) {
        if (!dfs(dep)) {
          issues.push(
            makeIssue(
              'compile',
              'error',
              `identity key reference cycle involving '${name}' -> '${dep}'`,
              '$.identities',
              '$',
              { code: 'E4001' },
            ),
          );
          return false;
        }
      }
    }
    visit.set(name, 2);
    topoOrder.push(name);
    return true;
  };
  for (const name of specs.keys()) {
    if ((visit.get(name) ?? 0) === 0) dfs(name);
  }

  return { specs, topoOrder, issues };
}

type RawEntityOcc = {
  type: string;
  segs: Seg[];
  path: string;
  val: CoreValue;
  ty: IrType;
  parentOcc?: RawEntityOcc;
  parentFallbackPath: string;
  depth: number;
};

function collectEntityOccurrences(
  val: CoreValue,
  ty: IrType | undefined,
  types: Map<string, IrType>,
  idTypes: Set<string>,
  segs: Seg[],
  parentOcc: RawEntityOcc | undefined,
  parentContainerPath: string,
  depth: number,
  out: RawEntityOcc[],
): void {
  if (!ty) return;
  if (ty.k === 'named') {
    if (ty.name === 'ref' || ty.name === 'quantity') return;
    let nextParent = parentOcc;
    if (idTypes.has(ty.name) && val.k === 'object') {
      const occ: RawEntityOcc = {
        type: ty.name,
        segs,
        path: pathStr(segs),
        val,
        ty,
        parentOcc,
        parentFallbackPath: parentContainerPath,
        depth,
      };
      out.push(occ);
      nextParent = occ;
    }
    const target = types.get(ty.name);
    if (target) {
      collectEntityOccurrences(
        val,
        target,
        types,
        idTypes,
        segs,
        nextParent,
        parentContainerPath,
        depth + 1,
        out,
      );
    }
    return;
  }
  if (ty.k === 'union') {
    const arm = unwrapUnionForValue(val, ty, types);
    if (arm) {
      collectEntityOccurrences(
        val,
        arm,
        types,
        idTypes,
        segs,
        parentOcc,
        parentContainerPath,
        depth,
        out,
      );
    }
    return;
  }
  if (ty.k === 'isect') {
    const members = collectRecordMembersFromIrType(ty, types);
    if (members.found && val.k === 'object') {
      for (const [k, v] of val.entries) {
        const mem = members.members.get(k);
        if (mem?.type) {
          collectEntityOccurrences(
            v,
            mem.type,
            types,
            idTypes,
            [...segs, k],
            parentOcc,
            pathStr(segs),
            depth + 1,
            out,
          );
        }
      }
    }
    return;
  }
  if (ty.k === 'array' && val.k === 'array') {
    const containerPath = pathStr(segs);
    for (let i = 0; i < val.items.length; i++) {
      collectEntityOccurrences(
        val.items[i],
        ty.elem,
        types,
        idTypes,
        [...segs, i],
        parentOcc,
        containerPath,
        depth + 1,
        out,
      );
    }
    return;
  }
  if (ty.k === 'map' && val.k === 'object') {
    const containerPath = pathStr(segs);
    for (const [k, v] of val.entries) {
      collectEntityOccurrences(
        v,
        ty.val,
        types,
        idTypes,
        [...segs, mapKey(k)],
        parentOcc,
        containerPath,
        depth + 1,
        out,
      );
    }
    return;
  }
  if (ty.k === 'record' && val.k === 'object') {
    const rec = collectRecordMembersFromIrType(ty, types);
    const curPath = pathStr(segs);
    for (const [k, v] of val.entries) {
      const mem = rec.members.get(k);
      if (mem?.type) {
        collectEntityOccurrences(
          v,
          mem.type,
          types,
          idTypes,
          [...segs, k],
          parentOcc,
          curPath,
          depth + 1,
          out,
        );
      }
    }
  }
}

function stripSyntheticRefRoot(raw: string): string {
  for (const prefix of ['before', 'after', '__next']) {
    if (raw === prefix) return '$';
    if (raw.startsWith(`${prefix}.`) || raw.startsWith(`${prefix}[`))
      return '$' + raw.slice(prefix.length);
  }
  return raw;
}

function normalizeRefPathRoot(raw: string, rootReplacement: string): string {
  if (raw === '$') return rootReplacement;
  if (raw.startsWith('$.') || raw.startsWith('$[')) return rootReplacement + raw.slice(1);
  return raw;
}

function encodeTaggedKeyPart(val: CoreValue): string {
  switch (val.k) {
    case 'string':
      return `str:${val.v}`;
    case 'int':
      return `int:${val.v.toString()}`;
    case 'bool':
      return `bool:${val.v ? 'true' : 'false'}`;
    case 'float':
      return `flt:${canonicalFloat(val.v)}`;
    case 'null':
      return 'null';
    default:
      return coreValueToJson(val);
  }
}

function encodeBareKeyPart(val: CoreValue): string {
  switch (val.k) {
    case 'string':
      return val.v;
    case 'int':
      return val.v.toString();
    case 'bool':
      return val.v ? 'true' : 'false';
    default:
      return encodeTaggedKeyPart(val);
  }
}

function indexSnapshotEntities(
  snapshot: CoreValue,
  rootTy: IrType,
  types: Map<string, IrType>,
  specs: Map<string, EntityIdSpecInternal>,
  topoOrder: string[],
  contractName: string,
  phase: 'before_state' | 'after_state',
): SnapshotEntityIndex {
  const byType = new Map<string, Map<string, IndexedEntity>>();
  const byPath = new Map<string, IndexedEntity>();
  const duplicates: TransitionIssue[] = [];
  for (const tName of topoOrder) byType.set(tName, new Map());

  const idTypes = new Set(topoOrder);
  const rawOccs: RawEntityOcc[] = [];
  collectEntityOccurrences(snapshot, rootTy, types, idTypes, ['$'], undefined, '$', 0, rawOccs);

  const occByPath = new Map<string, IndexedEntity>();
  const scopePrefixFor = phase === 'before_state' ? 'before' : 'after';

  // Resolve in (topoOrder rank, tree depth) order so parent entities & ref-key targets settle first.
  const rankMap = new Map<string, number>();
  topoOrder.forEach((t, idx) => rankMap.set(t, idx));
  const sortedOccs = [...rawOccs].sort((a, b) => {
    const r = (rankMap.get(a.type) ?? 0) - (rankMap.get(b.type) ?? 0);
    if (r !== 0) return r;
    if (a.depth !== b.depth) return a.depth - b.depth;
    return cmpPath(a.segs, b.segs);
  });

  for (const occ of sortedOccs) {
    if (occ.val.k !== 'object') continue;
    const spec = specs.get(occ.type);
    if (!spec) continue;
    const entryMap = new Map(occ.val.entries);
    const localParts: string[] = [];

    if (spec.keyFields.length === 1) {
      const kf = spec.keyFields[0];
      const kv = entryMap.get(kf);
      const refTarget = spec.refDeps.get(kf);
      if (refTarget && kv && kv.k === 'string') {
        const targetEnt = occByPath.get(stripSyntheticRefRoot(kv.v));
        localParts.push(targetEnt ? targetEnt.key : stripSyntheticRefRoot(kv.v));
      } else if (kv) {
        const tagged = spec.scalarTagsNeeded.get(kf) === true;
        localParts.push(tagged ? encodeTaggedKeyPart(kv) : encodeBareKeyPart(kv));
      } else {
        localParts.push('');
      }
    } else {
      for (const kf of spec.keyFields) {
        const kv = entryMap.get(kf);
        const refTarget = spec.refDeps.get(kf);
        if (refTarget && kv && kv.k === 'string') {
          const targetEnt = occByPath.get(stripSyntheticRefRoot(kv.v));
          localParts.push(`ref:${targetEnt ? targetEnt.key : stripSyntheticRefRoot(kv.v)}`);
        } else if (kv) {
          localParts.push(encodeTaggedKeyPart(kv));
        } else {
          localParts.push('');
        }
      }
    }

    const localKey = localParts.length === 1 ? localParts[0] : JSON.stringify(localParts);
    let effectiveKey = localKey;
    let scopeKey = '__universe__';
    if (spec.scope === 'parent') {
      const parentIndexed = occ.parentOcc ? occByPath.get(occ.parentOcc.path) : undefined;
      const parentPrefix = parentIndexed ? parentIndexed.key : occ.parentFallbackPath;
      scopeKey = parentPrefix;
      effectiveKey = `${parentPrefix}${spec.separator}${localKey}`;
    }

    const indexed: IndexedEntity = {
      type: occ.type,
      key: effectiveKey,
      localKey,
      segs: occ.segs,
      path: occ.path,
      scopeKey,
      rawValue: occ.val,
      ty: occ.ty,
    };

    const tMap = byType.get(occ.type)!;
    const existing = tMap.get(effectiveKey);
    if (existing) {
      const pathScoped = scopePathFromDeclPath(scopePrefixFor, occ.path);
      duplicates.push(
        makeIssue(
          'identity',
          'error',
          `duplicate entity identity for '${occ.type}' key ${JSON.stringify(effectiveKey)} (conflicts with ${existing.path})`,
          pathScoped,
          occ.path,
          {
            code: 'E6001',
            id: `${contractName}.${occ.type}.__unique_identity`,
            ...(phase === 'before_state'
              ? { before_path: existing.path, after_path: occ.path }
              : { before_path: existing.path, after_path: occ.path }),
            entity: { type: occ.type, key: effectiveKey },
          },
        ),
      );
    } else {
      tMap.set(effectiveKey, indexed);
    }
    byPath.set(occ.path, indexed);
    occByPath.set(occ.path, indexed);
  }

  return { byType, byPath, duplicates: sortTransitionIssues(duplicates) };
}

function normalizeCoreValueForIdentityDiff(
  val: CoreValue,
  ty: IrType | undefined,
  types: Map<string, IrType>,
  byPath: Map<string, IndexedEntity>,
  skipDerived: boolean = false,
): CoreValue {
  if (!ty) return val;
  if (ty.k === 'named') {
    if (ty.name === 'ref') {
      if (val.k === 'string') {
        const norm = stripSyntheticRefRoot(val.v);
        const target = byPath.get(norm);
        if (target) {
          return cv.obj([
            ['__id_ref', cv.bool(true)],
            ['type', cv.str(target.type)],
            ['key', cv.str(target.key)],
          ]);
        }
        return cv.obj([
          ['__raw_ref', cv.bool(true)],
          ['path', cv.str(norm)],
        ]);
      }
      return val;
    }
    if (ty.name === 'quantity') return val;
    return normalizeCoreValueForIdentityDiff(val, types.get(ty.name), types, byPath, skipDerived);
  }
  if (ty.k === 'union') {
    if (val.k === 'string') {
      const hasRef = ty.arms.some(
        (a) =>
          findRefTargetTypeName(a, types) !== undefined || (a.k === 'named' && a.name === 'ref'),
      );
      if (hasRef) {
        const norm = stripSyntheticRefRoot(val.v);
        const target = byPath.get(norm);
        if (target) {
          return cv.obj([
            ['__id_ref', cv.bool(true)],
            ['type', cv.str(target.type)],
            ['key', cv.str(target.key)],
          ]);
        }
      }
    }
    const arm = unwrapUnionForValue(val, ty, types);
    return arm ? normalizeCoreValueForIdentityDiff(val, arm, types, byPath, skipDerived) : val;
  }
  if (ty.k === 'array' && val.k === 'array') {
    return cv.arr(
      val.items.map((item) =>
        normalizeCoreValueForIdentityDiff(item, ty.elem, types, byPath, skipDerived),
      ),
    );
  }
  if (ty.k === 'map' && val.k === 'object') {
    return cv.obj(
      val.entries.map(([k, v]) => [
        k,
        normalizeCoreValueForIdentityDiff(v, ty.val, types, byPath, skipDerived),
      ]),
    );
  }
  if ((ty.k === 'record' || ty.k === 'isect') && val.k === 'object') {
    const rec = collectRecordMembersFromIrType(ty, types);
    return cv.obj(
      val.entries
        .filter(([k]) => {
          const kind = rec.members.get(k)?.kind;
          return kind !== 'hidden' && (!skipDerived || kind !== 'derived');
        })
        .map(([k, v]) => [
          k,
          normalizeCoreValueForIdentityDiff(
            v,
            rec.members.get(k)?.type,
            types,
            byPath,
            skipDerived,
          ),
        ]),
    );
  }
  return val;
}

function diffEntityFields(
  beforeEnt: IndexedEntity,
  afterEnt: IndexedEntity,
  types: Map<string, IrType>,
  beforeByPath: Map<string, IndexedEntity>,
  afterByPath: Map<string, IndexedEntity>,
): string[] {
  if (beforeEnt.rawValue.k !== 'object' || afterEnt.rawValue.k !== 'object') return [];
  const rec = collectRecordMembersFromIrType(beforeEnt.ty, types);
  const bMap = new Map(beforeEnt.rawValue.entries);
  const aMap = new Map(afterEnt.rawValue.entries);
  const keys = new Set<string>([...bMap.keys(), ...aMap.keys()]);
  const modified: string[] = [];

  for (const k of keys) {
    const mem = rec.members.get(k);
    if (mem?.kind === 'hidden') continue;
    const bv = bMap.get(k);
    const av = aMap.get(k);
    if (!bv && !av) continue;
    if (!bv || !av) {
      modified.push(k);
      continue;
    }
    const nb = normalizeCoreValueForIdentityDiff(bv, mem?.type, types, beforeByPath);
    const na = normalizeCoreValueForIdentityDiff(av, mem?.type, types, afterByPath);
    if (coreValueToJson(nb) !== coreValueToJson(na)) modified.push(k);
  }
  modified.sort();
  return modified;
}

// ---------------- Diff API & DiffView ----------------

export type EntityDiffStatus =
  'added' | 'removed' | 'moved' | 'modified' | 'moved_and_modified' | 'unchanged';

export type EntityDiffItem = {
  type: string;
  key: string;
  status: EntityDiffStatus;
  moved: boolean;
  modified: boolean;
  before_path: string | null;
  after_path: string | null;
  modified_fields: string[];
};

export type EntityTypeDiffGroup = {
  added: EntityDiffItem[];
  removed: EntityDiffItem[];
  moved: EntityDiffItem[];
  modified: EntityDiffItem[];
  unchanged: EntityDiffItem[];
};

export type StateDiff = {
  ok: boolean;
  stuttering: boolean;
  has_changes: boolean;
  before_hash: string;
  after_hash: string;
  by_type: Record<string, EntityTypeDiffGroup>;
  changes: EntityDiffItem[];
  issues: TransitionIssue[];
};

function computeStateDiffFromIndexed(
  beforeHash: string,
  afterHash: string,
  beforeIdx: SnapshotEntityIndex,
  afterIdx: SnapshotEntityIndex,
  topoOrder: string[],
  types: Map<string, IrType>,
  issues: TransitionIssue[],
): StateDiff {
  const by_type: Record<string, EntityTypeDiffGroup> = {};
  const changes: EntityDiffItem[] = [];

  for (const tName of topoOrder) {
    const bMap = beforeIdx.byType.get(tName) ?? new Map<string, IndexedEntity>();
    const aMap = afterIdx.byType.get(tName) ?? new Map<string, IndexedEntity>();
    const group: EntityTypeDiffGroup = {
      added: [],
      removed: [],
      moved: [],
      modified: [],
      unchanged: [],
    };
    const keys = [...new Set([...bMap.keys(), ...aMap.keys()])].sort();

    for (const key of keys) {
      const bEnt = bMap.get(key);
      const aEnt = aMap.get(key);
      if (!bEnt && aEnt) {
        const item: EntityDiffItem = {
          type: tName,
          key,
          status: 'added',
          moved: false,
          modified: false,
          before_path: null,
          after_path: aEnt.path,
          modified_fields: [],
        };
        group.added.push(item);
        changes.push(item);
      } else if (bEnt && !aEnt) {
        const item: EntityDiffItem = {
          type: tName,
          key,
          status: 'removed',
          moved: false,
          modified: false,
          before_path: bEnt.path,
          after_path: null,
          modified_fields: [],
        };
        group.removed.push(item);
        changes.push(item);
      } else if (bEnt && aEnt) {
        const moved = bEnt.path !== aEnt.path;
        const modified_fields = diffEntityFields(
          bEnt,
          aEnt,
          types,
          beforeIdx.byPath,
          afterIdx.byPath,
        );
        const modified = modified_fields.length > 0;
        const status: EntityDiffStatus =
          moved && modified
            ? 'moved_and_modified'
            : moved
              ? 'moved'
              : modified
                ? 'modified'
                : 'unchanged';
        const item: EntityDiffItem = {
          type: tName,
          key,
          status,
          moved,
          modified,
          before_path: bEnt.path,
          after_path: aEnt.path,
          modified_fields,
        };
        if (moved) group.moved.push(item);
        if (modified) group.modified.push(item);
        if (moved || modified) changes.push(item);
        else group.unchanged.push(item);
      }
    }
    by_type[tName] = group;
  }

  return {
    ok: !hasErrorIssues(issues),
    stuttering: beforeHash === afterHash,
    has_changes: beforeHash !== afterHash,
    before_hash: beforeHash,
    after_hash: afterHash,
    by_type,
    changes,
    issues: sortTransitionIssues(issues),
  };
}

function diffToCoreValue(diff: StateDiff, topoOrder: string[]): CoreValue {
  const entries: [string, CoreValue][] = [
    ['stuttering', cv.bool(diff.stuttering)],
    ['has_changes', cv.bool(diff.has_changes)],
    ['before_hash', cv.str(diff.before_hash)],
    ['after_hash', cv.str(diff.after_hash)],
  ];
  for (const tName of topoOrder) {
    const grp = diff.by_type[tName] ?? {
      added: [],
      removed: [],
      moved: [],
      modified: [],
      unchanged: [],
    };
    entries.push([
      tName,
      cv.obj([
        ['added', cv.arr(grp.added.map((x) => cv.str(x.key)))],
        ['removed', cv.arr(grp.removed.map((x) => cv.str(x.key)))],
        ['moved', cv.arr(grp.moved.map((x) => cv.str(x.key)))],
        ['modified', cv.arr(grp.modified.map((x) => cv.str(x.key)))],
        ['unchanged', cv.arr(grp.unchanged.map((x) => cv.str(x.key)))],
      ]),
    ]);
  }
  return cv.obj(entries);
}

// ---------------- Cross-state View Types (`StateView`, `EntityView`, `CandidateView`, `DiffView`) ----------------

function rtToIrType(rt: any): IrType | undefined {
  if (!rt || typeof rt !== 'object') return undefined;
  if (rt.t === 'prim') return { k: 'prim', name: rt.name };
  if (rt.t === 'lit') {
    if (rt.v === null) return { k: 'lit', value: { k: 'null' } };
    if (typeof rt.v === 'boolean') return { k: 'lit', value: { k: 'bool', v: rt.v } };
    if (typeof rt.v === 'bigint') return { k: 'lit', value: { k: 'int', v: rt.v.toString() } };
    if (typeof rt.v === 'number')
      return { k: 'lit', value: { k: 'float', v: canonicalFloat(rt.v) } };
    if (typeof rt.v === 'string') return { k: 'lit', value: { k: 'string', v: rt.v } };
  }
  if (rt.t === 'arr') {
    const elem = rtToIrType(rt.elem);
    if (elem) return { k: 'array', elem };
  }
  if (rt.t === 'map') {
    const key = rtToIrType(rt.key);
    const val = rtToIrType(rt.val);
    if (key && val) return { k: 'map', key, val };
  }
  if (rt.t === 'ref') {
    const target = rtToIrType(rt.target);
    if (target) return { k: 'named', name: 'ref', args: [target] };
  }
  if (rt.t === 'union') {
    const arms = (rt.arms as any[]).map(rtToIrType);
    if (arms.every((a) => a !== undefined)) return { k: 'union', arms: arms };
  }
  if (rt.t === 'rec' && typeof rt.name === 'string') {
    return { k: 'named', name: rt.name, args: [] };
  }
  return undefined;
}

function resolveDerivedFieldTypeFromModel(
  model: CompiledModel,
  recName: string | undefined,
  fieldName: string,
): IrType | undefined {
  if (!recName) return undefined;
  const rt = model.linkedEntry.env.resolve({ k: 'named', name: recName, args: [] });
  if (!rt || rt.t !== 'rec' || !Array.isArray(rt.members)) return undefined;
  const mem = rt.members.find((m: any) => m.name === fieldName);
  if (!mem || !mem.type) return undefined;
  return rtToIrType(mem.type);
}

type ViewMode = 'state' | 'entity' | 'candidate';

function buildViewIrTypes(
  mode: ViewMode,
  prefix: string,
  stateDecls: IrDecl[],
  stateTypes: Map<string, IrType>,
  stateModel: CompiledModel,
  idTypes: Set<string>,
  refTargetRewrite?: (ty: IrType) => IrType,
): { viewDecls: IrDecl[]; mapName: (orig: string) => string; rewriteType: (ty: IrType) => IrType } {
  const renamed = new Map<string, string>();
  const visiting = new Set<string>();
  const extraDecls: IrDecl[] = [];
  const mapName = (orig: string): string => `${prefix}${orig}`;

  const directRefShape = (
    ty: IrType,
  ): { singleRef: boolean; nullable: boolean; arrRef: boolean; mapRef: boolean } => {
    const base = resolveBaseIrType(ty, stateTypes);
    if (!base) return { singleRef: false, nullable: false, arrRef: false, mapRef: false };
    if (base.k === 'named' && base.name === 'ref') {
      const targetName = findRefTargetTypeName(base, stateTypes);
      if (!targetName || idTypes.has(targetName)) {
        return { singleRef: true, nullable: false, arrRef: false, mapRef: false };
      }
    }
    if (base.k === 'union') {
      const nonNull = base.arms.filter((a) => !isNullIr(a, stateTypes));
      const hasNull = base.arms.some((a) => isNullIr(a, stateTypes));
      if (nonNull.length === 1 && nonNull[0].k === 'named' && nonNull[0].name === 'ref') {
        const targetName = findRefTargetTypeName(nonNull[0], stateTypes);
        if (!targetName || idTypes.has(targetName)) {
          return { singleRef: true, nullable: hasNull, arrRef: false, mapRef: false };
        }
      }
    }
    if (base.k === 'array' && findRefTargetTypeName(base.elem, stateTypes)) {
      return { singleRef: false, nullable: false, arrRef: true, mapRef: false };
    }
    if (base.k === 'map' && findRefTargetTypeName(base.val, stateTypes)) {
      return { singleRef: false, nullable: false, arrRef: false, mapRef: true };
    }
    return { singleRef: false, nullable: false, arrRef: false, mapRef: false };
  };

  const rewriteType = (ty: IrType, enclosingRec?: string): IrType => {
    switch (ty.k) {
      case 'prim':
        if (mode === 'candidate' && ty.name === 'uint') return { k: 'prim', name: 'int' };
        return ty;
      case 'lit':
        return ty;
      case 'range':
        if (mode === 'candidate') {
          return { k: 'prim', name: ty.lo.k === 'float' || ty.hi.k === 'float' ? 'float' : 'int' };
        }
        return ty;
      case 'pattern':
        if (mode === 'candidate') return { k: 'prim', name: 'string' };
        return ty;
      case 'array':
        return { ...ty, elem: rewriteType(ty.elem, enclosingRec) };
      case 'map':
        return { k: 'map', key: rewriteType(ty.key), val: rewriteType(ty.val, enclosingRec) };
      case 'union':
        return { k: 'union', arms: ty.arms.map((a) => rewriteType(a, enclosingRec)) };
      case 'isect':
        return { k: 'isect', arms: ty.arms.map((a) => rewriteType(a, enclosingRec)) };
      case 'func':
        return {
          k: 'func',
          params: ty.params.map((p) => rewriteType(p)),
          ret: rewriteType(ty.ret),
        };
      case 'named': {
        if (ty.name === 'quantity') return ty;
        if (
          mode === 'candidate' &&
          (ty.name === 'int' ||
            ty.name === 'uint' ||
            ty.name === 'float' ||
            ty.name === 'string' ||
            ty.name === 'bool' ||
            ty.name === 'null')
        ) {
          return { k: 'prim', name: ty.name === 'uint' ? 'int' : ty.name };
        }
        if (ty.name === 'ref') {
          const targetArg = ty.args[0]
            ? refTargetRewrite
              ? refTargetRewrite(ty.args[0])
              : rewriteType(ty.args[0])
            : ({ k: 'prim', name: 'string' } as IrType);
          const refTy: IrType = { k: 'named', name: 'ref', args: [targetArg] };
          if (mode === 'candidate') {
            // In CandidateView, string must precede ref so JS ref string paths pass union discrimination.
            return { k: 'union', arms: [{ k: 'prim', name: 'string' }, refTy] };
          }
          return refTy;
        }
        if (stateTypes.has(ty.name)) {
          ensureNamedView(ty.name);
          return {
            k: 'named',
            name: mapName(ty.name),
            args: ty.args.map((a) => rewriteType(a)),
            ...(mode !== 'candidate' && ty.preds !== undefined ? { preds: ty.preds } : {}),
            ...(ty.ext ? { ext: rewriteType(ty.ext, ty.name) } : {}),
          };
        }
        return ty;
      }
      case 'record': {
        const members: IrMember[] = [];
        let sawDerived = false;
        const walkMembers = (mems: IrMember[]): void => {
          for (const mem of mems) {
            if (mem.m === 'assert' || mem.m === 'context') continue;
            if (mem.m === 'when') {
              walkMembers(mem.body);
              continue;
            }
            if (mem.m === 'hidden') {
              sawDerived = true;
              continue;
            }
            if (mem.m === 'derived') {
              sawDerived = true;
              if (mode !== 'candidate') {
                const resolvedTy =
                  mem.type ?? resolveDerivedFieldTypeFromModel(stateModel, enclosingRec, mem.name);
                if (resolvedTy) {
                  members.push({
                    m: 'required',
                    name: mem.name,
                    type: rewriteType(resolvedTy, enclosingRec),
                  });
                }
              }
              continue;
            }
            const rType = rewriteType(mem.type, enclosingRec);
            if (mode !== 'candidate' && mem.m === 'defaulted') {
              members.push({ m: 'required', name: mem.name, type: rType });
            } else if (mem.m === 'defaulted') {
              members.push({ m: 'defaulted', name: mem.name, type: rType, expr: mem.expr });
            } else {
              members.push({ m: mem.m, name: mem.name, type: rType });
            }

            if (mode === 'entity') {
              const info = directRefShape(mem.type);
              if (info.singleRef) {
                const strOrNull: IrType =
                  info.nullable || mem.m === 'optional'
                    ? {
                        k: 'union',
                        arms: [
                          { k: 'prim', name: 'string' },
                          { k: 'prim', name: 'null' },
                        ],
                      }
                    : { k: 'prim', name: 'string' };
                members.push({ m: 'required', name: `${mem.name}__key`, type: strOrNull });
              } else if (info.arrRef) {
                members.push({
                  m: 'required',
                  name: `${mem.name}__keys`,
                  type: { k: 'array', elem: { k: 'prim', name: 'string' } },
                });
              } else if (info.mapRef) {
                members.push({
                  m: 'required',
                  name: `${mem.name}__keys`,
                  type: {
                    k: 'map',
                    key: { k: 'prim', name: 'string' },
                    val: { k: 'prim', name: 'string' },
                  },
                });
              }
            }
          }
        };
        walkMembers(ty.members);
        return {
          k: 'record',
          members,
          open: mode === 'candidate' ? ty.open || sawDerived : ty.open,
        };
      }
    }
  };

  const ensureNamedView = (name: string): void => {
    if (renamed.has(name) || visiting.has(name)) return;
    visiting.add(name);
    const vName = mapName(name);
    renamed.set(name, vName);
    const orig = stateDecls.find((d) => d.d === 'type' && d.name === name);
    if (orig && orig.d === 'type') {
      extraDecls.push({
        d: 'type',
        name: vName,
        ...(orig.params ? { params: orig.params } : {}),
        type: rewriteType(orig.type, name),
      });
    }
    visiting.delete(name);
  };

  for (const d of stateDecls) {
    if (d.d === 'type') ensureNamedView(d.name);
  }

  return { viewDecls: extraDecls, mapName, rewriteType: (ty) => rewriteType(ty) };
}

function buildProjectedCoreValue(
  val: CoreValue,
  ty: IrType | undefined,
  types: Map<string, IrType>,
  byPath: Map<string, IndexedEntity>,
  rootReplacement: string,
  includeKeyHelpers: boolean,
): CoreValue {
  if (!ty) return val;
  if (ty.k === 'named') {
    if (ty.name === 'ref') {
      return val.k === 'string'
        ? cv.str(normalizeRefPathRoot(stripSyntheticRefRoot(val.v), rootReplacement))
        : val;
    }
    if (ty.name === 'quantity') return val;
    const t = types.get(ty.name);
    return t
      ? buildProjectedCoreValue(val, t, types, byPath, rootReplacement, includeKeyHelpers)
      : val;
  }
  if (ty.k === 'union') {
    if (val.k === 'string') {
      const hasRef = ty.arms.some(
        (a) =>
          findRefTargetTypeName(a, types) !== undefined || (a.k === 'named' && a.name === 'ref'),
      );
      if (hasRef) {
        return cv.str(normalizeRefPathRoot(stripSyntheticRefRoot(val.v), rootReplacement));
      }
    }
    const arm = unwrapUnionForValue(val, ty, types);
    return arm
      ? buildProjectedCoreValue(val, arm, types, byPath, rootReplacement, includeKeyHelpers)
      : val;
  }
  if (ty.k === 'array' && val.k === 'array') {
    return cv.arr(
      val.items.map((it) =>
        buildProjectedCoreValue(it, ty.elem, types, byPath, rootReplacement, includeKeyHelpers),
      ),
    );
  }
  if (ty.k === 'map' && val.k === 'object') {
    return cv.obj(
      val.entries.map(([k, v]) => [
        k,
        buildProjectedCoreValue(v, ty.val, types, byPath, rootReplacement, includeKeyHelpers),
      ]),
    );
  }
  if ((ty.k === 'record' || ty.k === 'isect') && val.k === 'object') {
    const rec = collectRecordMembersFromIrType(ty, types);
    const valMap = new Map(val.entries);
    const out: [string, CoreValue][] = [];
    for (const [k, v] of val.entries) {
      const mem = rec.members.get(k);
      if (mem?.kind === 'hidden') continue;
      out.push([
        k,
        buildProjectedCoreValue(v, mem?.type, types, byPath, rootReplacement, includeKeyHelpers),
      ]);
    }
    if (includeKeyHelpers) {
      for (const [fName, mem] of rec.members) {
        if (
          !mem.type ||
          (mem.kind !== 'required' && mem.kind !== 'optional' && mem.kind !== 'defaulted')
        ) {
          continue;
        }
        const fBase = resolveBaseIrType(mem.type, types);
        const rawFieldVal = valMap.get(fName);
        if (!fBase) continue;
        const singleTarget =
          fBase.k === 'named' && fBase.name === 'ref'
            ? findRefTargetTypeName(fBase, types)
            : fBase.k === 'union'
              ? fBase.arms.map((a) => findRefTargetTypeName(a, types)).find((x) => x !== undefined)
              : undefined;
        if (singleTarget !== undefined || (fBase.k === 'named' && fBase.name === 'ref')) {
          let keyVal: CoreValue = cv.null();
          if (rawFieldVal && rawFieldVal.k === 'string') {
            const ent = byPath.get(stripSyntheticRefRoot(rawFieldVal.v));
            if (ent) keyVal = cv.str(ent.key);
          }
          out.push([`${fName}__key`, keyVal]);
        } else if (fBase.k === 'array' && findRefTargetTypeName(fBase.elem, types)) {
          const items: CoreValue[] = [];
          if (rawFieldVal && rawFieldVal.k === 'array') {
            for (const elemVal of rawFieldVal.items) {
              if (elemVal.k === 'string') {
                const ent = byPath.get(stripSyntheticRefRoot(elemVal.v));
                if (ent) items.push(cv.str(ent.key));
              }
            }
          }
          out.push([`${fName}__keys`, cv.arr(items)]);
        } else if (fBase.k === 'map' && findRefTargetTypeName(fBase.val, types)) {
          const kv: [string, CoreValue][] = [];
          if (rawFieldVal && rawFieldVal.k === 'object') {
            for (const [mk, mv] of rawFieldVal.entries) {
              if (mv.k === 'string') {
                const ent = byPath.get(stripSyntheticRefRoot(mv.v));
                if (ent) kv.push([mk, cv.str(ent.key)]);
              }
            }
          }
          out.push([`${fName}__keys`, cv.obj(kv)]);
        }
      }
    }
    return cv.obj(out);
  }
  return val;
}

function buildEntitiesMapCoreValue(
  idx: SnapshotEntityIndex,
  topoOrder: string[],
  types: Map<string, IrType>,
  rootReplacement: string,
): CoreValue {
  const top: [string, CoreValue][] = [];
  for (const tName of topoOrder) {
    const tMap = idx.byType.get(tName) ?? new Map<string, IndexedEntity>();
    const mapEntries: [string, CoreValue][] = [];
    for (const [key, ent] of tMap) {
      mapEntries.push([
        key,
        buildProjectedCoreValue(ent.rawValue, ent.ty, types, idx.byPath, rootReplacement, true),
      ]);
    }
    top.push([tName, cv.obj(mapEntries)]);
  }
  return cv.obj(top);
}

function prepareCandidateForStateModel(
  val: CoreValue,
  ty: IrType | undefined,
  types: Map<string, IrType>,
): CoreValue {
  if (!ty) return val;
  if (ty.k === 'named') {
    if (ty.name === 'ref') {
      return val.k === 'string' ? cv.str(stripSyntheticRefRoot(val.v)) : val;
    }
    if (ty.name === 'quantity') return val;
    const t = types.get(ty.name);
    return t ? prepareCandidateForStateModel(val, t, types) : val;
  }
  if (ty.k === 'union') {
    if (val.k === 'string') {
      const hasRef = ty.arms.some(
        (a) =>
          findRefTargetTypeName(a, types) !== undefined || (a.k === 'named' && a.name === 'ref'),
      );
      if (hasRef) return cv.str(stripSyntheticRefRoot(val.v));
    }
    const arm = unwrapUnionForValue(val, ty, types);
    return arm ? prepareCandidateForStateModel(val, arm, types) : val;
  }
  if (ty.k === 'array' && val.k === 'array') {
    return cv.arr(val.items.map((item) => prepareCandidateForStateModel(item, ty.elem, types)));
  }
  if (ty.k === 'map' && val.k === 'object') {
    return cv.obj(
      val.entries.map(([k, v]) => [k, prepareCandidateForStateModel(v, ty.val, types)]),
    );
  }
  if ((ty.k === 'record' || ty.k === 'isect') && val.k === 'object') {
    const rec = collectRecordMembersFromIrType(ty, types);
    const out: [string, CoreValue][] = [];
    for (const [k, v] of val.entries) {
      const mem = rec.members.get(k);
      if (mem?.kind === 'derived' || mem?.kind === 'hidden') continue;
      out.push([k, prepareCandidateForStateModel(v, mem?.type, types)]);
    }
    return cv.obj(out);
  }
  return val;
}

// ---------------- Shared module declaration merging & extraction ----------------

function rewriteMemberTypeRefs(mem: IrMember, map: Map<string, string>): IrMember {
  if (mem.m === 'required' || mem.m === 'optional' || mem.m === 'defaulted') {
    return { ...mem, type: rewriteTypeRefs(mem.type, map) };
  }
  if ((mem.m === 'derived' || mem.m === 'hidden') && mem.type) {
    return { ...mem, type: rewriteTypeRefs(mem.type, map) };
  }
  if (mem.m === 'when') {
    return { ...mem, body: mem.body.map((b) => rewriteMemberTypeRefs(b, map)) };
  }
  return mem;
}

function rewriteTypeRefs(ty: IrType, map: Map<string, string>): IrType {
  if (map.size === 0) return ty;
  switch (ty.k) {
    case 'prim':
    case 'lit':
    case 'range':
    case 'pattern':
      return ty;
    case 'array':
      return { ...ty, elem: rewriteTypeRefs(ty.elem, map) };
    case 'map':
      return { k: 'map', key: rewriteTypeRefs(ty.key, map), val: rewriteTypeRefs(ty.val, map) };
    case 'union':
      return { k: 'union', arms: ty.arms.map((a) => rewriteTypeRefs(a, map)) };
    case 'isect':
      return { k: 'isect', arms: ty.arms.map((a) => rewriteTypeRefs(a, map)) };
    case 'func':
      return {
        k: 'func',
        params: ty.params.map((p) => rewriteTypeRefs(p, map)),
        ret: rewriteTypeRefs(ty.ret, map),
      };
    case 'record':
      return { ...ty, members: ty.members.map((m) => rewriteMemberTypeRefs(m, map)) };
    case 'named':
      return {
        k: 'named',
        name: map.get(ty.name) ?? ty.name,
        args: ty.args.map((a) => rewriteTypeRefs(a, map)),
        ...(ty.preds ? { preds: ty.preds } : {}),
        ...(ty.ext ? { ext: rewriteTypeRefs(ty.ext, map) } : {}),
      };
  }
}

function mergeSharedDecls(
  stateDecls: IrDecl[],
  eventDecls: IrDecl[],
  extraDiagnostics: IrDecl[],
): { baseDecls: IrDecl[]; eventRenameMap: Map<string, string> } {
  const out: IrDecl[] = [];
  const existing = new Map<string, IrDecl>();
  const eventRenameMap = new Map<string, string>();

  for (const d of stateDecls) {
    if (d.d === 'input' || d.d === 'output') continue;
    out.push(d);
    if ('name' in d && typeof d.name === 'string') existing.set(`${d.d}:${d.name}`, d);
  }
  for (const d of eventDecls) {
    if (d.d === 'type') {
      const prev = existing.get(`type:${d.name}`);
      if (prev && prev.d === 'type' && encType(prev.type) !== encType(d.type)) {
        eventRenameMap.set(d.name, `__evt_${d.name}`);
      }
    }
  }
  for (const d of eventDecls) {
    if (d.d === 'input' || d.d === 'output') continue;
    if (d.d === 'type') {
      const renamed = eventRenameMap.get(d.name);
      if (renamed) {
        out.push({ ...d, name: renamed, type: rewriteTypeRefs(d.type, eventRenameMap) });
        continue;
      }
      if (existing.has(`type:${d.name}`)) continue;
      out.push({ ...d, type: rewriteTypeRefs(d.type, eventRenameMap) });
      existing.set(`type:${d.name}`, d);
      continue;
    }
    if ('name' in d && typeof d.name === 'string') {
      const k = `${d.d}:${d.name}`;
      if (existing.has(k)) continue;
      existing.set(k, d);
    }
    out.push(d);
  }
  for (const d of extraDiagnostics) {
    if (d.d === 'diagnostic' && !existing.has(`diagnostic:${d.name}`)) {
      out.push(d);
      existing.set(`diagnostic:${d.name}`, d);
    }
  }
  return { baseDecls: out, eventRenameMap };
}

function extractRootModelInfo(
  env: IrEnvelope,
  preferredTypeName?: string,
):
  | {
      wrapperKey: string;
      stripRoot: string;
      rootType: IrType;
      rootName: string;
      decls: IrDecl[];
      types: Map<string, IrType>;
      normalizedEnvelope: IrEnvelope;
    }
  | undefined {
  const entryMod = env.modules.find((m) => m.id === env.entry);
  if (!entryMod) return undefined;
  const decls = entryMod.declarations;
  const types = new Map<string, IrType>();
  const inputs: Extract<IrDecl, { d: 'input' }>[] = [];
  let lastTypeDecl: Extract<IrDecl, { d: 'type' }> | undefined;

  for (const d of decls) {
    if (d.d === 'type') {
      types.set(d.name, d.type);
      lastTypeDecl = d;
    } else if (d.d === 'input') {
      inputs.push(d);
    }
  }

  const stateInput =
    inputs.find((i) => i.name === 'state') ??
    inputs.find((i) => i.name === '__value') ??
    (inputs.length === 1 ? inputs[0] : undefined);

  if (preferredTypeName) {
    if (
      !types.has(preferredTypeName) &&
      !(stateInput?.type.k === 'named' && stateInput.type.name === preferredTypeName)
    ) {
      return undefined;
    }
    if (stateInput) {
      return {
        wrapperKey: stateInput.name,
        stripRoot: stateInput.name,
        rootType: { k: 'named', name: preferredTypeName, args: [] },
        rootName: preferredTypeName,
        decls,
        types,
        normalizedEnvelope: env,
      };
    }
    const synthType: IrType = { k: 'named', name: preferredTypeName, args: [] };
    const synthEnv: IrEnvelope = {
      ...env,
      modules: env.modules.map((m) =>
        m.id === env.entry
          ? {
              ...m,
              declarations: [...m.declarations, { d: 'input', name: 'state', type: synthType }],
            }
          : m,
      ),
    };
    return {
      wrapperKey: 'state',
      stripRoot: 'state',
      rootType: synthType,
      rootName: preferredTypeName,
      decls,
      types,
      normalizedEnvelope: synthEnv,
    };
  }

  if (stateInput) {
    return {
      wrapperKey: stateInput.name,
      stripRoot: stateInput.name,
      rootType: stateInput.type,
      rootName: stateInput.type.k === 'named' ? stateInput.type.name : (lastTypeDecl?.name ?? '_'),
      decls,
      types,
      normalizedEnvelope: env,
    };
  }

  if (lastTypeDecl) {
    const synthType: IrType = { k: 'named', name: lastTypeDecl.name, args: [] };
    const synthEnv: IrEnvelope = {
      ...env,
      modules: env.modules.map((m) =>
        m.id === env.entry
          ? {
              ...m,
              declarations: [...m.declarations, { d: 'input', name: '__value', type: synthType }],
            }
          : m,
      ),
    };
    return {
      wrapperKey: '__value',
      stripRoot: '__value',
      rootType: synthType,
      rootName: lastTypeDecl.name,
      decls,
      types,
      normalizedEnvelope: synthEnv,
    };
  }

  return undefined;
}

// ---------------- Shared eval wrapper & Diff/Entity IR builders ----------------

function evalModel(model: CompiledModel, rawInputs: Record<string, CoreValue>, outputs: string[]) {
  const inputs: Record<string, CoreInput> = {};
  for (const [k, v] of Object.entries(rawInputs)) {
    inputs[k] = { kind: 'value', value: v };
  }
  return model.evaluateValueOnly({ inputs, outputs });
}

function buildDiffRootIrDecls(topoOrder: string[]): { decls: IrDecl[]; diffRootType: IrType } {
  const decls: IrDecl[] = [];
  const strArr: IrType = { k: 'array', elem: { k: 'prim', name: 'string' } };
  const rootMembers: IrMember[] = [
    { m: 'required', name: 'stuttering', type: { k: 'prim', name: 'bool' } },
    { m: 'required', name: 'has_changes', type: { k: 'prim', name: 'bool' } },
    { m: 'required', name: 'before_hash', type: { k: 'prim', name: 'string' } },
    { m: 'required', name: 'after_hash', type: { k: 'prim', name: 'string' } },
  ];
  for (const tName of topoOrder) {
    const diffTypeName = `__Diff_${tName}`;
    decls.push({
      d: 'type',
      name: diffTypeName,
      type: {
        k: 'record',
        open: false,
        members: [
          { m: 'required', name: 'added', type: strArr },
          { m: 'required', name: 'removed', type: strArr },
          { m: 'required', name: 'moved', type: strArr },
          { m: 'required', name: 'modified', type: strArr },
          { m: 'required', name: 'unchanged', type: strArr },
        ],
      },
    });
    rootMembers.push({
      m: 'required',
      name: tName,
      type: { k: 'named', name: diffTypeName, args: [] },
    });
  }
  return { decls, diffRootType: { k: 'record', open: false, members: rootMembers } };
}

function buildEntitiesMapIrType(topoOrder: string[], mapName: (orig: string) => string): IrType {
  return {
    k: 'record',
    open: false,
    members: topoOrder.map((tName) => ({
      m: 'required',
      name: tName,
      type: {
        k: 'map',
        key: { k: 'prim', name: 'string' },
        val: { k: 'named', name: mapName(tName), args: [] },
      },
    })),
  };
}

function compileSyntheticPhaseModel(
  decls: IrDecl[],
  fileTag: string,
): { model?: CompiledModel; issues: TransitionIssue[] } {
  const res = compileModel({
    ir_version: IR_VERSION,
    entry: fileTag,
    modules: [{ id: fileTag, declarations: decls }],
    extensions: [],
  });
  if (!res.ok || !res.model) {
    return {
      issues: res.diagnostics.map((d) => coreDiagToPhaseIssue(d, 'compile', undefined, undefined)),
    };
  }
  return { model: res.model, issues: [] };
}

function collectDiagnosticNames(decls: IrDecl[]): Set<string> {
  const s = new Set<string>();
  for (const d of decls) if (d.d === 'diagnostic') s.add(d.name);
  return s;
}

function normalizeAssertDiagId(
  diag: CoreDiagnostic,
  scopePrefix: string,
  diagNames: Set<string>,
): string | undefined {
  if (!diag.id) return undefined;
  const colonIdx = diag.id.indexOf(':');
  const rawAfter = colonIdx >= 0 ? diag.id.slice(colonIdx + 1) : diag.id;
  if (diagNames.has(rawAfter)) return rawAfter;
  const dotIdx = rawAfter.indexOf('.');
  const assertPart = dotIdx >= 0 ? rawAfter.slice(dotIdx + 1) : rawAfter;
  return `${scopePrefix}.${assertPart}`;
}

function assertionNamesFromMembers(members: IrMember[] | undefined): string[] {
  const names: string[] = [];
  if (!members) return names;
  for (const m of members) {
    if (m.m === 'assert') names.push(m.name);
    else if (m.m === 'when') names.push(...assertionNamesFromMembers(m.body));
  }
  return names;
}

// ---------------- Merge, Result, Trace & Inspection types ----------------

export type MergePolicy =
  'disjoint_entity_merge' | 'optimistic_serialize' | 'custom_domain_resolver';

export type MergeConflictKind =
  'modify_modify' | 'delete_modify' | 'add_add' | 'reorder' | 'invariant';

export type MergeConflict = {
  kind: MergeConflictKind;
  entity_type?: string;
  key?: string;
  field?: string;
  path: string;
  decl_path: string;
  base?: unknown;
  left?: unknown;
  right?: unknown;
  message: string;
};

export type CheckConcurrentMergeOptions<S = unknown> = {
  policy?: MergePolicy;
  expectedStateHash?: string;
  candidateMerged?: S;
  customResolver?: (conflict: MergeConflict) => unknown;
  incremental?: boolean;
};

export type MergeCheckResult<S = unknown> = {
  ok: boolean;
  policy: MergePolicy;
  merged_state?: S;
  merged_hash?: string;
  conflicts: MergeConflict[];
  issues: TransitionIssue[];
};

export type ValidateStateResult<S = unknown> = {
  ok: boolean;
  portable: boolean;
  value?: S;
  hash?: string;
  issues: TransitionIssue[];
  errors: TransitionIssue[];
  warnings: TransitionIssue[];
  infos: TransitionIssue[];
};

export type CheckInvariantsOptions = {
  incremental?: boolean;
};

export type CheckTransitionOptions = {
  transition?: string;
  incremental?: boolean;
  enforceDeterministicMatch?: boolean;
};

export type ApplyTransitionOptions = {
  transition?: string;
  incremental?: boolean;
};

export type TransitionResult<S = unknown> = {
  ok: boolean;
  portable: boolean;
  transition?: string;
  before_hash?: string;
  after_hash?: string;
  stuttering?: boolean;
  beforeState?: S;
  afterState?: S;
  diff?: StateDiff;
  issues: TransitionIssue[];
  errors: TransitionIssue[];
  warnings: TransitionIssue[];
  infos: TransitionIssue[];
};

export type TraceStepInput<E = unknown> = { event: E; transition?: string } | E;

export type SimulateTraceOptions = {
  maxSteps?: number;
  stopOnError?: boolean;
  incremental?: boolean;
};

export type TraceStepResult<S = unknown> = {
  index: number;
  ok: boolean;
  transition?: string;
  before_hash?: string;
  after_hash?: string;
  stuttering?: boolean;
  diff?: StateDiff;
  state?: S;
  issues: TransitionIssue[];
};

export type TraceResult<S = unknown> = {
  ok: boolean;
  final_state?: S;
  final_hash?: string;
  states: S[];
  hashes: string[];
  steps: TraceStepResult<S>[];
  issues: TransitionIssue[];
  errors: TransitionIssue[];
  warnings: TransitionIssue[];
  infos: TransitionIssue[];
};

export type CheckTraceOptions = {
  enforceDeterministicMatch?: boolean;
  incremental?: boolean;
};

export type TransitionInspection = {
  transition_ir_version: string;
  name: string;
  state_type: string;
  identities: IrEntityIdentity[];
  transition_names: string[];
  transitions: Record<
    string,
    {
      kind: 'function' | 'relation';
      has_compute: boolean;
      preconditions: string[];
      postconditions: string[];
      has_frame: boolean;
      dependencies: Record<string, StaticDependencyGraph>;
    }
  >;
  entity_invariants: { kind: IrEntityInvariant['kind']; name: string; type: string }[];
  state_invariants: string[];
  state_summary: ModelSummary;
};

function sliceIssues(issues: TransitionIssue[]): {
  issues: TransitionIssue[];
  errors: TransitionIssue[];
  warnings: TransitionIssue[];
  infos: TransitionIssue[];
} {
  const sorted = sortTransitionIssues(issues);
  return {
    issues: sorted,
    errors: sorted.filter((i) => i.severity === 'error'),
    warnings: sorted.filter((i) => i.severity === 'warn'),
    infos: sorted.filter((i) => i.severity === 'info'),
  };
}

// ---------------- Compiled runtime structures ----------------

type CompiledEntityInvariantRuntime =
  | {
      kind: 'immutable';
      spec: Extract<IrEntityInvariant, { kind: 'immutable' }>;
      diagModel?: CompiledModel;
    }
  | {
      kind: 'monotonic';
      spec: Extract<IrEntityInvariant, { kind: 'monotonic' }>;
      model: CompiledModel;
      reflexive: boolean;
    }
  | {
      kind: 'predicate';
      spec: Extract<IrEntityInvariant, { kind: 'on_matched' | 'on_added' | 'on_removed' }>;
      model: CompiledModel;
      localOnly: boolean;
      includeEntities: boolean;
      includeDiff: boolean;
      includeBefore: boolean;
      includeAfter: boolean;
    };

type CompiledMutableRuleRuntime = {
  type: string;
  keysModel?: CompiledModel;
  fields?: Set<string>;
};

type CompiledTransitionRuntime = {
  def: IrTransitionDef;
  eventModel?: CompiledModel;
  preconditionModel?: CompiledModel;
  computeModel?: CompiledModel;
  postconditionModel?: CompiledModel;
  frame?: IrFramePolicy;
  mutableRules: CompiledMutableRuleRuntime[];
  includeBeforeEntitiesInPre: boolean;
  includeBeforeEntitiesInCompute: boolean;
  includeEntitiesInPost: boolean;
  includeDiffInPost: boolean;
};

type CompiledStateInvariantRuntime = {
  model: CompiledModel;
  includeEntities: boolean;
  includeDiff: boolean;
};

type ValidatedSnapshot = {
  boundCore: CoreValue;
  hash: string;
  index: SnapshotEntityIndex;
};

export class CompiledTransition<State = any, Event = any> {
  private readonly envelope: TransitionIrEnvelope;
  private readonly stateModel: CompiledModel;
  private readonly eventModel?: CompiledModel;
  private readonly stateWrapperKey: string;
  private readonly stateStripRoot: string;
  private readonly stateRootType: IrType;
  private readonly stateTypes: Map<string, IrType>;
  private readonly eventWrapperKey?: string;
  private readonly eventStripRoot?: string;
  private readonly eventRootType?: IrType;
  private readonly eventTypes: Map<string, IrType>;
  private readonly stateBigIntPaths: Set<string>;
  private readonly eventBigIntPaths: Set<string>;
  private readonly strictJsSafeInt: boolean;
  private readonly identitiesMap: Map<string, EntityIdSpecInternal>;
  private readonly topoOrder: string[];
  private readonly entityInvariants: CompiledEntityInvariantRuntime[];
  private readonly transitions: Map<string, CompiledTransitionRuntime>;
  private readonly stateInvariant?: CompiledStateInvariantRuntime;
  private readonly diagNames: Set<string>;
  private readonly validatedCache = new Map<string, ValidatedSnapshot>();
  private readonly localEntityCache = new Map<string, TransitionIssue[]>();

  constructor(params: {
    envelope: TransitionIrEnvelope;
    stateModel: CompiledModel;
    eventModel?: CompiledModel;
    stateWrapperKey: string;
    stateStripRoot: string;
    stateRootType: IrType;
    stateTypes: Map<string, IrType>;
    eventWrapperKey?: string;
    eventStripRoot?: string;
    eventRootType?: IrType;
    eventTypes: Map<string, IrType>;
    stateBigIntPaths: Set<string>;
    eventBigIntPaths: Set<string>;
    strictJsSafeInt: boolean;
    identitiesMap: Map<string, EntityIdSpecInternal>;
    topoOrder: string[];
    entityInvariants: CompiledEntityInvariantRuntime[];
    transitions: Map<string, CompiledTransitionRuntime>;
    stateInvariant?: CompiledStateInvariantRuntime;
    diagNames: Set<string>;
  }) {
    this.envelope = params.envelope;
    this.stateModel = params.stateModel;
    this.eventModel = params.eventModel;
    this.stateWrapperKey = params.stateWrapperKey;
    this.stateStripRoot = params.stateStripRoot;
    this.stateRootType = params.stateRootType;
    this.stateTypes = params.stateTypes;
    this.eventWrapperKey = params.eventWrapperKey;
    this.eventStripRoot = params.eventStripRoot;
    this.eventRootType = params.eventRootType;
    this.eventTypes = params.eventTypes;
    this.stateBigIntPaths = params.stateBigIntPaths;
    this.eventBigIntPaths = params.eventBigIntPaths;
    this.strictJsSafeInt = params.strictJsSafeInt;
    this.identitiesMap = params.identitiesMap;
    this.topoOrder = params.topoOrder;
    this.entityInvariants = params.entityInvariants;
    this.transitions = params.transitions;
    this.stateInvariant = params.stateInvariant;
    this.diagNames = params.diagNames;
  }

  toIr(): TransitionIrEnvelope {
    return canonicalizeTransitionEnvelope(this.envelope);
  }

  serializeIr(): string {
    return serializeTransitionIr(this.envelope);
  }

  inspect(): TransitionInspection {
    const transitionsObj: TransitionInspection['transitions'] = {};
    for (const [name, tr] of this.transitions) {
      const dependencies: Record<string, StaticDependencyGraph> = {};
      if (tr.preconditionModel) dependencies.precondition = tr.preconditionModel.dependencies();
      if (tr.computeModel) dependencies.compute = tr.computeModel.dependencies();
      if (tr.postconditionModel) dependencies.postcondition = tr.postconditionModel.dependencies();
      transitionsObj[name] = {
        kind: tr.def.kind,
        has_compute: tr.def.kind === 'function',
        preconditions: assertionNamesFromMembers(tr.def.preconditions),
        postconditions: assertionNamesFromMembers(tr.def.postconditions),
        has_frame: tr.frame !== undefined,
        dependencies,
      };
    }
    return {
      transition_ir_version: this.envelope.transition_ir_version,
      name: this.envelope.name,
      state_type: this.envelope.state_type,
      identities: this.envelope.identities.map((id) => ({ ...id, key: [...id.key] })),
      transition_names: [...this.transitions.keys()],
      transitions: transitionsObj,
      entity_invariants: this.envelope.entity_invariants.map((ei) => ({
        kind: ei.kind,
        name: ei.name,
        type: ei.type,
      })),
      state_invariants: assertionNamesFromMembers(this.envelope.state_invariants),
      state_summary: this.stateModel.inspect(),
    };
  }

  toCanonicalStateCoreValue(state: unknown): CoreValue {
    const core = isCoreValueShape(state)
      ? state
      : irJsToCoreValue(state, this.stateRootType, this.stateTypes);
    const cleaned = prepareCandidateForStateModel(core, this.stateRootType, this.stateTypes);
    const res = evalModel(this.stateModel, { [this.stateWrapperKey]: cleaned }, [
      this.stateWrapperKey,
    ]);
    return res.outputsValue[this.stateWrapperKey] ?? core;
  }

  private bindAndValidateSnapshot(
    rawInput: unknown,
    phase: 'before_state' | 'after_state',
    allowDerivedStrip: boolean,
    incremental: boolean,
  ): { snap?: ValidatedSnapshot; issues: TransitionIssue[]; portable: boolean } {
    const scope = phase === 'before_state' ? 'before' : 'after';
    let rawCore: CoreValue;
    try {
      rawCore = isCoreValueShape(rawInput)
        ? rawInput
        : irJsToCoreValue(rawInput, this.stateRootType, this.stateTypes);
    } catch (err) {
      return {
        portable: true,
        issues: [
          makeIssue(phase, 'error', err instanceof Error ? err.message : String(err), scope, '$', {
            code: 'E4001',
          }),
        ],
      };
    }

    const bindInput = allowDerivedStrip
      ? prepareCandidateForStateModel(rawCore, this.stateRootType, this.stateTypes)
      : rawCore;

    const cacheKey = `${phase}:${allowDerivedStrip ? '1' : '0'}:${coreValueToJson(bindInput)}`;
    if (incremental) {
      const cached = this.validatedCache.get(cacheKey);
      if (cached && cached.index.duplicates.length === 0) {
        return { snap: cached, issues: [], portable: this.stateModel.inspect().portable };
      }
    }

    const res = evalModel(this.stateModel, { [this.stateWrapperKey]: bindInput }, [
      this.stateWrapperKey,
    ]);
    const issues: TransitionIssue[] = res.diagnostics.map((d) =>
      coreDiagToPhaseIssue(d, phase, this.stateStripRoot, scope),
    );
    const boundCore = res.outputsValue[this.stateWrapperKey];
    if (!res.ok || !boundCore) {
      return { issues: sortTransitionIssues(issues), portable: res.portable };
    }

    const index = indexSnapshotEntities(
      boundCore,
      this.stateRootType,
      this.stateTypes,
      this.identitiesMap,
      this.topoOrder,
      this.envelope.name,
      phase,
    );
    const allIssues = sortTransitionIssues([...issues, ...index.duplicates]);
    const hash = sha256Hex([canonicalCoreValueToJson(boundCore)]);
    const snap: ValidatedSnapshot = { boundCore, hash, index };
    if (incremental && allIssues.length === 0) {
      if (this.validatedCache.size > 4096) this.validatedCache.clear();
      this.validatedCache.set(cacheKey, snap);
    }
    return { snap, issues: allIssues, portable: res.portable };
  }

  private coreStateToHost(
    boundCore: CoreValue,
    phase: TransitionPhase,
    scope: 'before' | 'after' | undefined,
    issues: TransitionIssue[],
  ): State {
    return irCoreValueToHost(
      boundCore,
      this.stateRootType,
      this.stateTypes,
      this.stateBigIntPaths,
      ['$'],
      issues,
      phase,
      scope,
      this.strictJsSafeInt,
    ) as State;
  }

  validateState(state: State, opts?: { allowDerivedFields?: boolean }): ValidateStateResult<State> {
    const bound = this.bindAndValidateSnapshot(
      state,
      'before_state',
      opts?.allowDerivedFields ?? false,
      false,
    );
    if (!bound.snap || hasErrorIssues(bound.issues)) {
      return {
        ok: false,
        portable: bound.portable,
        ...sliceIssues(bound.issues),
      };
    }
    const issues = [...bound.issues];
    const hostVal = this.coreStateToHost(bound.snap.boundCore, 'before_state', 'before', issues);
    const sliced = sliceIssues(issues);
    const ok = sliced.errors.length === 0;
    return {
      ok,
      portable: bound.portable,
      ...(ok ? { value: hostVal, hash: bound.snap.hash } : {}),
      ...sliced,
    };
  }

  diff(before: State, after: State): StateDiff {
    const bRes = this.bindAndValidateSnapshot(before, 'before_state', false, false);
    const aRes = this.bindAndValidateSnapshot(after, 'after_state', false, false);
    const allIssues = [...bRes.issues, ...aRes.issues];
    if (!bRes.snap || !aRes.snap) {
      return {
        ok: false,
        stuttering: false,
        has_changes: bRes.snap?.hash !== aRes.snap?.hash,
        before_hash: bRes.snap?.hash ?? '',
        after_hash: aRes.snap?.hash ?? '',
        by_type: {},
        changes: [],
        issues: sortTransitionIssues(allIssues),
      };
    }
    return computeStateDiffFromIndexed(
      bRes.snap.hash,
      aRes.snap.hash,
      bRes.snap.index,
      aRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      allIssues,
    );
  }

  private resolveTransitionAndEvent(
    event: Event,
    transitionName?: string,
  ): {
    tr?: CompiledTransitionRuntime;
    boundEvent?: CoreValue;
    issues: TransitionIssue[];
  } {
    let baseEventCore: CoreValue | undefined;
    const issues: TransitionIssue[] = [];

    if (this.eventModel && this.eventWrapperKey && this.eventRootType) {
      let evRawCore: CoreValue;
      try {
        evRawCore = isCoreValueShape(event)
          ? event
          : irJsToCoreValue(event, this.eventRootType, this.eventTypes);
      } catch (err) {
        return {
          issues: [
            makeIssue(
              'event',
              'error',
              err instanceof Error ? err.message : String(err),
              'event',
              '$',
              {
                code: 'E4001',
                event_path: '$',
              },
            ),
          ],
        };
      }
      const evRes = evalModel(this.eventModel, { [this.eventWrapperKey]: evRawCore }, [
        this.eventWrapperKey,
      ]);
      for (const d of evRes.diagnostics) {
        issues.push(coreDiagToPhaseIssue(d, 'event', this.eventStripRoot, 'event'));
      }
      if (!evRes.ok || !evRes.outputsValue[this.eventWrapperKey]) {
        return { issues: sortTransitionIssues(issues) };
      }
      baseEventCore = evRes.outputsValue[this.eventWrapperKey];
    }

    const matchesTag = (tr: CompiledTransitionRuntime, evCore: CoreValue | undefined): boolean => {
      if (!tr.def.tag_field || !tr.def.tag_value) return true;
      if (!evCore || evCore.k !== 'object') return false;
      const f = evCore.entries.find(([k]) => k === tr.def.tag_field)?.[1];
      if (!f) return false;
      const tv = tr.def.tag_value;
      if (tv.k === 'string') return f.k === 'string' && f.v === tv.v;
      if (tv.k === 'int') return f.k === 'int' && f.v.toString() === tv.v;
      if (tv.k === 'bool') return f.k === 'bool' && f.v === tv.v;
      if (tv.k === 'null') return f.k === 'null';
      return false;
    };

    const bindTransitionEvent = (
      tr: CompiledTransitionRuntime,
      evInput: CoreValue | undefined,
    ): { ok: boolean; bound?: CoreValue; errs: TransitionIssue[] } => {
      if (!matchesTag(tr, evInput ?? baseEventCore)) {
        return {
          ok: false,
          errs: [
            makeIssue(
              'event',
              'error',
              `event tag field '${tr.def.tag_field}' did not match transition '${tr.def.name}'`,
              `event.${tr.def.tag_field}`,
              `$.${tr.def.tag_field}`,
              { code: 'E4001', event_path: `$.${tr.def.tag_field}` },
            ),
          ],
        };
      }
      if (tr.eventModel && tr.def.event_type) {
        let rawArm: CoreValue;
        try {
          rawArm =
            evInput ??
            baseEventCore ??
            (isCoreValueShape(event)
              ? event
              : irJsToCoreValue(event, tr.def.event_type, this.eventTypes));
        } catch (err) {
          return {
            ok: false,
            errs: [
              makeIssue(
                'event',
                'error',
                err instanceof Error ? err.message : String(err),
                'event',
                '$',
                {
                  code: 'E4001',
                  event_path: '$',
                },
              ),
            ],
          };
        }
        const armRes = evalModel(tr.eventModel, { __event: rawArm }, ['__event']);
        const errs = armRes.diagnostics.map((d) =>
          coreDiagToPhaseIssue(d, 'event', '__event', 'event'),
        );
        if (!armRes.ok || !armRes.outputsValue.__event) return { ok: false, errs };
        return { ok: true, bound: armRes.outputsValue.__event, errs };
      }
      const fallbackCore =
        evInput ??
        baseEventCore ??
        (isCoreValueShape(event) ? event : irJsToCoreValue(event, undefined, this.eventTypes));
      return { ok: true, bound: fallbackCore, errs: [] };
    };

    if (transitionName !== undefined) {
      const tr = this.transitions.get(transitionName);
      if (!tr) {
        return {
          issues: sortTransitionIssues([
            ...issues,
            makeIssue('event', 'error', `unknown transition '${transitionName}'`, 'event', '$', {
              code: 'E4001',
            }),
          ]),
        };
      }
      const res = bindTransitionEvent(tr, baseEventCore);
      issues.push(...res.errs);
      if (!res.ok) return { issues: sortTransitionIssues(issues) };
      return { tr, boundEvent: res.bound, issues: sortTransitionIssues(issues) };
    }

    if (this.transitions.size === 0) {
      return {
        issues: sortTransitionIssues([
          ...issues,
          makeIssue('event', 'error', 'no transitions defined in contract', 'event', '$', {
            code: 'E4001',
          }),
        ]),
      };
    }

    const rawEventObj: CoreValue | undefined =
      baseEventCore ??
      (() => {
        try {
          return isCoreValueShape(event)
            ? event
            : irJsToCoreValue(event, undefined, this.eventTypes);
        } catch {
          return undefined;
        }
      })();

    const matches: { tr: CompiledTransitionRuntime; bound: CoreValue }[] = [];
    for (const tr of this.transitions.values()) {
      if (this.transitions.size > 1 && !tr.def.tag_field && !tr.def.event_type) continue;
      const attempt = bindTransitionEvent(tr, baseEventCore ?? rawEventObj);
      if (attempt.ok && attempt.bound !== undefined) {
        matches.push({ tr, bound: attempt.bound });
      }
    }

    if (matches.length === 1) {
      return {
        tr: matches[0].tr,
        boundEvent: matches[0].bound,
        issues: sortTransitionIssues(issues),
      };
    }

    const msg =
      matches.length === 0
        ? 'event did not match any transition'
        : `event ambiguously matched transitions: ${matches.map((m) => m.tr.def.name).join(', ')}`;
    return {
      issues: sortTransitionIssues([
        ...issues,
        makeIssue('event', 'error', msg, 'event', '$', { code: 'E4001', event_path: '$' }),
      ]),
    };
  }

  private evalFramePolicy(
    tr: CompiledTransitionRuntime,
    beforeSnap: ValidatedSnapshot,
    boundEvent: CoreValue | undefined,
    beforeEntitiesState: CoreValue,
    diff: StateDiff,
  ): TransitionIssue[] {
    const frame = tr.frame;
    if (!frame) return [];
    const issues: TransitionIssue[] = [];
    const ruleId = `${this.envelope.name}.${tr.def.name}.__frame`;

    // Resolve permitted mutable keys/fields from mutable_entities rules
    const allowedAllFieldsTypes = new Set<string>();
    const allowedWholeFieldsByType = new Map<string, Set<string>>();
    const allowedKeyAllFields = new Map<string, Set<string>>();
    const allowedKeySpecificFields = new Map<string, Map<string, Set<string>>>();

    for (let i = 0; i < (frame.mutable_entities?.length ?? 0); i++) {
      const rule = frame.mutable_entities![i];
      const runtimeRule = tr.mutableRules[i];
      if (!rule.keys_expr) {
        if (!rule.fields) {
          allowedAllFieldsTypes.add(rule.type);
        } else {
          const set = allowedWholeFieldsByType.get(rule.type) ?? new Set<string>();
          for (const f of rule.fields) set.add(f);
          allowedWholeFieldsByType.set(rule.type, set);
        }
        continue;
      }
      if (!runtimeRule?.keysModel) continue;
      const keyRes = evalModel(
        runtimeRule.keysModel,
        {
          before: beforeSnap.boundCore,
          ...(boundEvent !== undefined ? { event: boundEvent } : {}),
          before_entities: beforeEntitiesState,
        },
        ['__keys'],
      );
      for (const d of keyRes.diagnostics) {
        issues.push(coreDiagToPhaseIssue(d, 'frame', '__keys', 'before', { idOverride: ruleId }));
      }
      const rawKeys = keyRes.outputsValue.__keys;
      const keysList: string[] = [];
      if (rawKeys?.k === 'string') keysList.push(rawKeys.v);
      else if (rawKeys?.k === 'array') {
        for (const it of rawKeys.items) {
          if (it.k === 'string') keysList.push(it.v);
        }
      }
      for (const k of keysList) {
        if (!rule.fields) {
          const set = allowedKeyAllFields.get(rule.type) ?? new Set<string>();
          set.add(k);
          allowedKeyAllFields.set(rule.type, set);
        } else {
          let m = allowedKeySpecificFields.get(rule.type);
          if (!m) {
            m = new Map();
            allowedKeySpecificFields.set(rule.type, m);
          }
          const fs = m.get(k) ?? new Set<string>();
          for (const f of rule.fields) fs.add(f);
          m.set(k, fs);
        }
      }
    }

    const allowAddSet = new Set(frame.allow_add ?? []);
    const forbidAddSet = new Set(frame.forbid_add ?? []);
    const allowRemoveSet = new Set(frame.allow_remove ?? []);
    const forbidRemoveSet = new Set(frame.forbid_remove ?? []);

    for (const tName of this.topoOrder) {
      const grp = diff.by_type[tName];
      if (!grp) continue;

      const canAdd =
        !forbidAddSet.has(tName) && (frame.default === 'allow_all' || allowAddSet.has(tName));
      if (!canAdd) {
        for (const item of grp.added) {
          const afterP = item.after_path ?? '$';
          issues.push(
            makeIssue(
              'frame',
              'error',
              `frame policy forbids adding '${tName}' key ${JSON.stringify(item.key)} in '${tr.def.name}'`,
              scopePathFromDeclPath('after', afterP),
              afterP,
              {
                code: 'E6001',
                id: ruleId,
                after_path: afterP,
                entity: { type: tName, key: item.key },
              },
            ),
          );
        }
      }

      const canRemove =
        !forbidRemoveSet.has(tName) && (frame.default === 'allow_all' || allowRemoveSet.has(tName));
      if (!canRemove) {
        for (const item of grp.removed) {
          const beforeP = item.before_path ?? '$';
          issues.push(
            makeIssue(
              'frame',
              'error',
              `frame policy forbids removing '${tName}' key ${JSON.stringify(item.key)} in '${tr.def.name}'`,
              scopePathFromDeclPath('before', beforeP),
              beforeP,
              {
                code: 'E6001',
                id: ruleId,
                before_path: beforeP,
                entity: { type: tName, key: item.key },
              },
            ),
          );
        }
      }

      if (frame.default === 'preserve_unmentioned') {
        for (const item of grp.modified) {
          if (allowedAllFieldsTypes.has(tName)) continue;
          if (allowedKeyAllFields.get(tName)?.has(item.key)) continue;
          const typeFields = allowedWholeFieldsByType.get(tName);
          const keyFields = allowedKeySpecificFields.get(tName)?.get(item.key);

          for (const f of item.modified_fields) {
            if (typeFields?.has(f) || keyFields?.has(f)) continue;
            const afterBase = item.after_path ?? '$';
            const beforeBase = item.before_path ?? '$';
            const afterField = dotSpellable(f)
              ? `${afterBase}.${f}`
              : `${afterBase}[${JSON.stringify(f)}]`;
            const beforeField = dotSpellable(f)
              ? `${beforeBase}.${f}`
              : `${beforeBase}[${JSON.stringify(f)}]`;
            issues.push(
              makeIssue(
                'frame',
                'error',
                `frame policy forbids modifying '${tName}' key ${JSON.stringify(item.key)} field '${f}' in '${tr.def.name}'`,
                scopePathFromDeclPath('after', afterField),
                afterField,
                {
                  code: 'E6001',
                  id: ruleId,
                  before_path: beforeField,
                  after_path: afterField,
                  entity: { type: tName, key: item.key },
                },
              ),
            );
          }
        }
      }
    }

    return issues;
  }

  private evalEntityInvariants(
    beforeSnap: ValidatedSnapshot,
    afterSnap: ValidatedSnapshot,
    diff: StateDiff,
    beforeEntities: CoreValue,
    afterEntities: CoreValue,
    diffCore: CoreValue,
    incremental: boolean,
  ): TransitionIssue[] {
    if (this.entityInvariants.length === 0) return [];
    const issues: TransitionIssue[] = [];

    const bEntViewByType = new Map<string, Map<string, CoreValue>>();
    if (beforeEntities.k === 'object') {
      for (const [t, m] of beforeEntities.entries) {
        bEntViewByType.set(t, new Map(m.k === 'object' ? m.entries : []));
      }
    }
    const aEntViewByType = new Map<string, Map<string, CoreValue>>();
    if (afterEntities.k === 'object') {
      for (const [t, m] of afterEntities.entries) {
        aEntViewByType.set(t, new Map(m.k === 'object' ? m.entries : []));
      }
    }

    for (let idx = 0; idx < this.entityInvariants.length; idx++) {
      const ei = this.entityInvariants[idx];
      const tName = ei.spec.type;
      const bIndexed = beforeSnap.index.byType.get(tName) ?? new Map<string, IndexedEntity>();
      const aIndexed = afterSnap.index.byType.get(tName) ?? new Map<string, IndexedEntity>();
      const bViewMap = bEntViewByType.get(tName) ?? new Map<string, CoreValue>();
      const aViewMap = aEntViewByType.get(tName) ?? new Map<string, CoreValue>();
      const grp = diff.by_type[tName];
      const diffByKey = new Map<string, EntityDiffItem>();
      if (grp) {
        for (const it of [
          ...grp.added,
          ...grp.removed,
          ...grp.moved,
          ...grp.modified,
          ...grp.unchanged,
        ]) {
          if (!diffByKey.has(it.key)) diffByKey.set(it.key, it);
        }
      }

      if (ei.kind === 'immutable') {
        const matchedKeys = [...aIndexed.keys()].filter((k) => bIndexed.has(k)).sort();
        const ruleId = `${this.envelope.name}.${tName}.${ei.spec.name}`;
        for (const key of matchedKeys) {
          const item = diffByKey.get(key);
          const bEnt = bIndexed.get(key)!;
          const aEnt = aIndexed.get(key)!;
          // Identity-normalized diff already treats reordered refs to the same entity key as unchanged!
          if (incremental && item && !item.modified) continue;
          const modSet = new Set(item?.modified_fields ?? []);
          for (const f of ei.spec.fields) {
            if (!modSet.has(f)) continue;
            const bField = dotSpellable(f)
              ? `${bEnt.path}.${f}`
              : `${bEnt.path}[${JSON.stringify(f)}]`;
            const aField = dotSpellable(f)
              ? `${aEnt.path}.${f}`
              : `${aEnt.path}[${JSON.stringify(f)}]`;
            let sev: IrSeverity = ei.spec.severity ?? 'error';
            let msg = `immutable field '${tName}.${f}' changed for key ${JSON.stringify(key)}`;
            let idOut = ruleId;
            if (ei.diagModel) {
              const diagRes = evalModel(
                ei.diagModel,
                {
                  before: beforeSnap.boundCore,
                  after: afterSnap.boundCore,
                  before_entity: bViewMap.get(key)!,
                  after_entity: aViewMap.get(key)!,
                  entity_key: cv.str(key),
                },
                ['__result'],
              );
              const d = diagRes.diagnostics[0];
              if (d) {
                sev = d.severity;
                msg = d.message;
                idOut =
                  normalizeAssertDiagId(d, `${this.envelope.name}.${tName}`, this.diagNames) ??
                  ruleId;
              }
            }
            issues.push(
              makeIssue(
                'entity_invariant',
                sev,
                msg,
                scopePathFromDeclPath('after', aField),
                aField,
                {
                  code: sev === 'error' ? 'E6001' : sev === 'warn' ? 'W6001' : 'I6001',
                  id: idOut,
                  before_path: bField,
                  after_path: aField,
                  entity: { type: tName, key },
                },
              ),
            );
          }
        }
        continue;
      }

      if (ei.kind === 'monotonic') {
        const matchedKeys = [...aIndexed.keys()].filter((k) => bIndexed.has(k)).sort();
        const ruleId = `${this.envelope.name}.${tName}.${ei.spec.name}`;
        for (const key of matchedKeys) {
          const item = diffByKey.get(key);
          const bEnt = bIndexed.get(key)!;
          const aEnt = aIndexed.get(key)!;
          // Stuttering/Reflexivity Law (§4.2): skip unchanged matched entities ONLY when reflexive!
          if (incremental && ei.reflexive && item && !item.modified) continue;
          const bView = bViewMap.get(key);
          const aView = aViewMap.get(key);
          if (!bView || !aView) continue;

          const evalRes = evalModel(
            ei.model,
            {
              before_entity: bView,
              after_entity: aView,
              entity_key: cv.str(key),
            },
            ['__result'],
          );
          const bField = dotSpellable(ei.spec.field)
            ? `${bEnt.path}.${ei.spec.field}`
            : `${bEnt.path}[${JSON.stringify(ei.spec.field)}]`;
          const aField = dotSpellable(ei.spec.field)
            ? `${aEnt.path}.${ei.spec.field}`
            : `${aEnt.path}[${JSON.stringify(ei.spec.field)}]`;
          for (const d of evalRes.diagnostics) {
            const sev = ei.spec.severity ?? d.severity;
            const code =
              d.code === 'E6001' || d.code === 'W6001' || d.code === 'I6001'
                ? sev === 'error'
                  ? 'E6001'
                  : sev === 'warn'
                    ? 'W6001'
                    : 'I6001'
                : d.code;
            issues.push(
              makeIssue(
                'entity_invariant',
                sev,
                d.message,
                scopePathFromDeclPath('after', aField),
                aField,
                {
                  code,
                  id:
                    normalizeAssertDiagId(d, `${this.envelope.name}.${tName}`, this.diagNames) ??
                    ruleId,
                  before_path: bField,
                  after_path: aField,
                  entity: { type: tName, key },
                },
              ),
            );
          }
        }
        continue;
      }

      // General predicate rules (`on_matched`, `on_added`, `on_removed`)
      const kind = ei.spec.kind;
      const keys =
        kind === 'on_matched'
          ? [...aIndexed.keys()].filter((k) => bIndexed.has(k)).sort()
          : kind === 'on_added'
            ? [...aIndexed.keys()].filter((k) => !bIndexed.has(k)).sort()
            : [...bIndexed.keys()].filter((k) => !aIndexed.has(k)).sort();

      for (const key of keys) {
        const bEnt = bIndexed.get(key);
        const aEnt = aIndexed.get(key);
        const bView = bViewMap.get(key);
        const aView = aViewMap.get(key);
        const item = diffByKey.get(key);
        const declPath = aEnt?.path ?? bEnt?.path ?? '$';
        const scopePath = aEnt
          ? scopePathFromDeclPath('after', aEnt.path)
          : scopePathFromDeclPath('before', bEnt!.path);

        let cacheKey: string | undefined;
        if (incremental && ei.localOnly) {
          cacheKey = [
            String(idx),
            key,
            bView ? coreValueToJson(bView) : '',
            aView ? coreValueToJson(aView) : '',
            item?.moved ? '1' : '0',
            JSON.stringify(item?.modified_fields ?? []),
          ].join('\0');
          const cached = this.localEntityCache.get(cacheKey);
          if (cached) {
            for (const c of cached) {
              issues.push({
                ...c,
                path: scopePath,
                decl_path: declPath,
                ...(bEnt ? { before_path: bEnt.path } : {}),
                ...(aEnt ? { after_path: aEnt.path } : {}),
                entity: { type: tName, key },
              });
            }
            continue;
          }
        }

        const inputs: Record<string, CoreValue> = {};
        if (ei.includeBefore) inputs.before = beforeSnap.boundCore;
        if (ei.includeAfter) inputs.after = afterSnap.boundCore;
        if (kind !== 'on_added' && bView) inputs.before_entity = bView;
        if (kind !== 'on_removed' && aView) inputs.after_entity = aView;
        inputs.entity_key = cv.str(key);
        if (kind === 'on_matched' && item) {
          inputs.moved = cv.bool(item.moved);
          inputs.modified_fields = cv.arr(item.modified_fields.map((f) => cv.str(f)));
        }
        if (ei.includeEntities) {
          inputs.before_entities = beforeEntities;
          inputs.after_entities = afterEntities;
        }
        if (ei.includeDiff) {
          inputs.diff = diffCore;
        }

        const evalRes = evalModel(ei.model, inputs, ['__result']);
        const relIssues: TransitionIssue[] = [];
        for (const d of evalRes.diagnostics) {
          const sev = ei.spec.severity ?? d.severity;
          const code =
            d.code === 'E6001' || d.code === 'W6001' || d.code === 'I6001'
              ? sev === 'error'
                ? 'E6001'
                : sev === 'warn'
                  ? 'W6001'
                  : 'I6001'
              : d.code;
          relIssues.push(
            makeIssue('entity_invariant', sev, d.message, scopePath, declPath, {
              code,
              id:
                normalizeAssertDiagId(d, `${this.envelope.name}.${tName}`, this.diagNames) ??
                `${this.envelope.name}.${tName}.${ei.spec.name}`,
              ...(bEnt ? { before_path: bEnt.path } : {}),
              ...(aEnt ? { after_path: aEnt.path } : {}),
              entity: { type: tName, key },
            }),
          );
        }
        if (cacheKey !== undefined) {
          if (this.localEntityCache.size > 4096) this.localEntityCache.clear();
          this.localEntityCache.set(cacheKey, relIssues);
        }
        issues.push(...relIssues);
      }
    }

    return issues;
  }

  private evalPostAndStateInvariants(
    beforeSnap: ValidatedSnapshot,
    afterSnap: ValidatedSnapshot,
    beforeEntities: CoreValue,
    afterEntities: CoreValue,
    diffCore: CoreValue,
    tr: CompiledTransitionRuntime | undefined,
    boundEvent: CoreValue | undefined,
    runPostconditions: boolean,
  ): TransitionIssue[] {
    const issues: TransitionIssue[] = [];

    if (runPostconditions && tr?.postconditionModel) {
      const inputs: Record<string, CoreValue> = {
        before: beforeSnap.boundCore,
        after: afterSnap.boundCore,
      };
      if (boundEvent !== undefined) inputs.event = boundEvent;
      if (tr.includeEntitiesInPost) {
        inputs.before_entities = beforeEntities;
        inputs.after_entities = afterEntities;
      }
      if (tr.includeDiffInPost) inputs.diff = diffCore;

      const res = evalModel(tr.postconditionModel, inputs, ['__result']);
      const scopePrefix = `${this.envelope.name}.${tr.def.name}`;
      for (const d of res.diagnostics) {
        issues.push(
          coreDiagToPhaseIssue(d, 'postcondition', '__result', 'after', {
            idOverride: normalizeAssertDiagId(d, scopePrefix, this.diagNames),
          }),
        );
      }
    }

    if (this.stateInvariant) {
      const inputs: Record<string, CoreValue> = {
        before: beforeSnap.boundCore,
        after: afterSnap.boundCore,
      };
      if (this.stateInvariant.includeEntities) {
        inputs.before_entities = beforeEntities;
        inputs.after_entities = afterEntities;
      }
      if (this.stateInvariant.includeDiff) inputs.diff = diffCore;

      const res = evalModel(this.stateInvariant.model, inputs, ['__result']);
      for (const d of res.diagnostics) {
        issues.push(
          coreDiagToPhaseIssue(d, 'state_invariant', '__result', 'after', {
            idOverride: normalizeAssertDiagId(d, this.envelope.name, this.diagNames),
          }),
        );
      }
    }

    return issues;
  }

  checkInvariants(
    before: State,
    after: State,
    options?: CheckInvariantsOptions,
  ): TransitionResult<State> {
    const incremental = options?.incremental ?? true;
    const bRes = this.bindAndValidateSnapshot(before, 'before_state', false, incremental);
    const aRes = this.bindAndValidateSnapshot(after, 'after_state', false, incremental);
    const early = [...bRes.issues, ...aRes.issues];
    if (!bRes.snap || !aRes.snap || hasErrorIssues(early)) {
      return {
        ok: false,
        portable: bRes.portable && aRes.portable,
        ...sliceIssues(early),
      };
    }

    const diff = computeStateDiffFromIndexed(
      bRes.snap.hash,
      aRes.snap.hash,
      bRes.snap.index,
      aRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      [],
    );
    const beforeEntities = buildEntitiesMapCoreValue(
      bRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      'before',
    );
    const afterEntities = buildEntitiesMapCoreValue(
      aRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      'after',
    );
    const diffCore = diffToCoreValue(diff, this.topoOrder);

    const issues: TransitionIssue[] = [...bRes.issues, ...aRes.issues];
    issues.push(
      ...this.evalEntityInvariants(
        bRes.snap,
        aRes.snap,
        diff,
        beforeEntities,
        afterEntities,
        diffCore,
        incremental,
      ),
    );
    issues.push(
      ...this.evalPostAndStateInvariants(
        bRes.snap,
        aRes.snap,
        beforeEntities,
        afterEntities,
        diffCore,
        undefined,
        undefined,
        false,
      ),
    );

    const beforeHost = this.coreStateToHost(bRes.snap.boundCore, 'before_state', 'before', issues);
    const afterHost = this.coreStateToHost(aRes.snap.boundCore, 'after_state', 'after', issues);
    const sliced = sliceIssues(issues);
    const ok = sliced.errors.length === 0;
    return {
      ok,
      portable: bRes.portable && aRes.portable,
      before_hash: bRes.snap.hash,
      after_hash: aRes.snap.hash,
      stuttering: diff.stuttering,
      beforeState: beforeHost,
      ...(ok ? { afterState: afterHost } : {}),
      diff,
      ...sliced,
    };
  }

  private runPreconditionAndCompute(
    bSnap: ValidatedSnapshot,
    tr: CompiledTransitionRuntime,
    boundEvent: CoreValue | undefined,
    beforeEntities: CoreValue,
    incremental: boolean,
  ): {
    ok: boolean;
    computedSnap?: ValidatedSnapshot;
    issues: TransitionIssue[];
    portable: boolean;
  } {
    const issues: TransitionIssue[] = [];
    let portable = true;

    if (tr.preconditionModel) {
      const inputs: Record<string, CoreValue> = { before: bSnap.boundCore };
      if (boundEvent !== undefined) inputs.event = boundEvent;
      if (tr.includeBeforeEntitiesInPre) inputs.before_entities = beforeEntities;
      const res = evalModel(tr.preconditionModel, inputs, ['__result']);
      portable = portable && res.portable;
      const scopePrefix = `${this.envelope.name}.${tr.def.name}`;
      for (const d of res.diagnostics) {
        issues.push(
          coreDiagToPhaseIssue(d, 'precondition', '__result', 'before', {
            idOverride: normalizeAssertDiagId(d, scopePrefix, this.diagNames),
          }),
        );
      }
      if (!res.ok || hasErrorIssues(issues)) {
        return { ok: false, issues: sortTransitionIssues(issues), portable };
      }
    }

    if (!tr.computeModel) {
      return { ok: true, issues: sortTransitionIssues(issues), portable };
    }

    const compInputs: Record<string, CoreValue> = { before: bSnap.boundCore };
    if (boundEvent !== undefined) compInputs.event = boundEvent;
    if (tr.includeBeforeEntitiesInCompute) compInputs.before_entities = beforeEntities;
    const compRes = evalModel(tr.computeModel, compInputs, ['__result']);
    portable = portable && compRes.portable;
    for (const d of compRes.diagnostics) {
      issues.push(coreDiagToPhaseIssue(d, 'compute', '__result', 'after'));
    }
    const rawNext = compRes.outputsValue.__result;
    if (!compRes.ok || !rawNext || hasErrorIssues(issues)) {
      return { ok: false, issues: sortTransitionIssues(issues), portable };
    }

    const afterRes = this.bindAndValidateSnapshot(rawNext, 'after_state', true, incremental);
    portable = portable && afterRes.portable;
    issues.push(...afterRes.issues);
    if (!afterRes.snap || hasErrorIssues(afterRes.issues)) {
      return { ok: false, issues: sortTransitionIssues(issues), portable };
    }

    return {
      ok: true,
      computedSnap: afterRes.snap,
      issues: sortTransitionIssues(issues),
      portable,
    };
  }

  apply(before: State, event: Event, options?: ApplyTransitionOptions): TransitionResult<State> {
    const incremental = options?.incremental ?? true;
    const bRes = this.bindAndValidateSnapshot(before, 'before_state', false, incremental);
    const evRes = this.resolveTransitionAndEvent(event, options?.transition);
    const early = [...bRes.issues, ...evRes.issues];
    if (!bRes.snap || !evRes.tr || hasErrorIssues(early)) {
      return {
        ok: false,
        portable: bRes.portable,
        ...(evRes.tr ? { transition: evRes.tr.def.name } : {}),
        ...sliceIssues(early),
      };
    }

    const tr = evRes.tr;
    if (tr.def.kind !== 'function') {
      return {
        ok: false,
        portable: bRes.portable,
        transition: tr.def.name,
        ...sliceIssues([
          ...early,
          makeIssue(
            'compute',
            'error',
            `cannot call apply() on relational transition '${tr.def.name}'; use check()`,
            'after',
            '$',
            { code: 'E4001' },
          ),
        ]),
      };
    }

    const beforeEntities = buildEntitiesMapCoreValue(
      bRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      'before',
    );
    const comp = this.runPreconditionAndCompute(
      bRes.snap,
      tr,
      evRes.boundEvent,
      beforeEntities,
      incremental,
    );
    if (!comp.ok || !comp.computedSnap) {
      return {
        ok: false,
        portable: bRes.portable && comp.portable,
        transition: tr.def.name,
        ...sliceIssues([...early, ...comp.issues]),
      };
    }

    const aSnap = comp.computedSnap;
    const diff = computeStateDiffFromIndexed(
      bRes.snap.hash,
      aSnap.hash,
      bRes.snap.index,
      aSnap.index,
      this.topoOrder,
      this.stateTypes,
      [],
    );
    const afterEntities = buildEntitiesMapCoreValue(
      aSnap.index,
      this.topoOrder,
      this.stateTypes,
      'after',
    );
    const diffCore = diffToCoreValue(diff, this.topoOrder);

    const issues: TransitionIssue[] = [
      ...early,
      ...comp.issues,
      ...this.evalFramePolicy(tr, bRes.snap, evRes.boundEvent, beforeEntities, diff),
      ...this.evalEntityInvariants(
        bRes.snap,
        aSnap,
        diff,
        beforeEntities,
        afterEntities,
        diffCore,
        incremental,
      ),
      ...this.evalPostAndStateInvariants(
        bRes.snap,
        aSnap,
        beforeEntities,
        afterEntities,
        diffCore,
        tr,
        evRes.boundEvent,
        true,
      ),
    ];

    const beforeHost = this.coreStateToHost(bRes.snap.boundCore, 'before_state', 'before', issues);
    const afterHost = this.coreStateToHost(aSnap.boundCore, 'after_state', 'after', issues);
    const sliced = sliceIssues(issues);
    const ok = sliced.errors.length === 0;
    return {
      ok,
      portable: bRes.portable && comp.portable,
      transition: tr.def.name,
      before_hash: bRes.snap.hash,
      after_hash: aSnap.hash,
      stuttering: diff.stuttering,
      beforeState: beforeHost,
      ...(ok ? { afterState: afterHost } : {}),
      diff,
      ...sliced,
    };
  }

  check(
    before: State,
    event: Event,
    after: State,
    options?: CheckTransitionOptions,
  ): TransitionResult<State> {
    const incremental = options?.incremental ?? true;
    const enforceDeterministic = options?.enforceDeterministicMatch ?? true;
    const bRes = this.bindAndValidateSnapshot(before, 'before_state', false, incremental);
    const evRes = this.resolveTransitionAndEvent(event, options?.transition);
    const earlyPhase12 = [...bRes.issues, ...evRes.issues];
    if (!bRes.snap || !evRes.tr || hasErrorIssues(earlyPhase12)) {
      return {
        ok: false,
        portable: bRes.portable,
        ...(evRes.tr ? { transition: evRes.tr.def.name } : {}),
        ...sliceIssues(earlyPhase12),
      };
    }

    const tr = evRes.tr;
    const beforeEntities = buildEntitiesMapCoreValue(
      bRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      'before',
    );
    const comp = this.runPreconditionAndCompute(
      bRes.snap,
      tr,
      evRes.boundEvent,
      beforeEntities,
      incremental,
    );
    if (!comp.ok) {
      return {
        ok: false,
        portable: bRes.portable && comp.portable,
        transition: tr.def.name,
        ...sliceIssues([...earlyPhase12, ...comp.issues]),
      };
    }

    const aRes = this.bindAndValidateSnapshot(after, 'after_state', false, incremental);
    if (!aRes.snap || hasErrorIssues(aRes.issues)) {
      return {
        ok: false,
        portable: bRes.portable && comp.portable && aRes.portable,
        transition: tr.def.name,
        ...sliceIssues([...earlyPhase12, ...comp.issues, ...aRes.issues]),
      };
    }

    const issues: TransitionIssue[] = [...earlyPhase12, ...comp.issues, ...aRes.issues];
    if (
      tr.def.kind === 'function' &&
      enforceDeterministic &&
      comp.computedSnap &&
      comp.computedSnap.hash !== aRes.snap.hash
    ) {
      issues.push(
        makeIssue(
          'postcondition',
          'error',
          `observed after state does not match deterministic compute() output of '${tr.def.name}'`,
          'after',
          '$',
          {
            code: 'E6001',
            id: `${this.envelope.name}.${tr.def.name}.__deterministic_match`,
            after_path: '$',
          },
        ),
      );
    }

    const diff = computeStateDiffFromIndexed(
      bRes.snap.hash,
      aRes.snap.hash,
      bRes.snap.index,
      aRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      [],
    );
    const afterEntities = buildEntitiesMapCoreValue(
      aRes.snap.index,
      this.topoOrder,
      this.stateTypes,
      'after',
    );
    const diffCore = diffToCoreValue(diff, this.topoOrder);

    issues.push(...this.evalFramePolicy(tr, bRes.snap, evRes.boundEvent, beforeEntities, diff));
    issues.push(
      ...this.evalEntityInvariants(
        bRes.snap,
        aRes.snap,
        diff,
        beforeEntities,
        afterEntities,
        diffCore,
        incremental,
      ),
    );
    issues.push(
      ...this.evalPostAndStateInvariants(
        bRes.snap,
        aRes.snap,
        beforeEntities,
        afterEntities,
        diffCore,
        tr,
        evRes.boundEvent,
        true,
      ),
    );

    const beforeHost = this.coreStateToHost(bRes.snap.boundCore, 'before_state', 'before', issues);
    const afterHost = this.coreStateToHost(aRes.snap.boundCore, 'after_state', 'after', issues);
    const sliced = sliceIssues(issues);
    const ok = sliced.errors.length === 0;
    return {
      ok,
      portable: bRes.portable && comp.portable && aRes.portable,
      transition: tr.def.name,
      before_hash: bRes.snap.hash,
      after_hash: aRes.snap.hash,
      stuttering: diff.stuttering,
      beforeState: beforeHost,
      ...(ok ? { afterState: afterHost } : {}),
      diff,
      ...sliced,
    };
  }

  simulateTrace(
    initialState: State,
    steps: TraceStepInput<Event>[],
    options?: SimulateTraceOptions,
  ): TraceResult<State> {
    const incremental = options?.incremental ?? true;
    const stopOnError = options?.stopOnError ?? true;
    const maxSteps = options?.maxSteps ?? steps.length;

    const init = this.validateState(initialState);
    if (!init.ok || init.value === undefined) {
      return { ok: false, states: [], hashes: [], steps: [], ...sliceIssues(init.issues) };
    }
    if (steps.length > maxSteps) {
      return {
        ok: false,
        states: [init.value],
        hashes: [init.hash!],
        steps: [],
        ...sliceIssues([
          ...init.issues,
          makeIssue(
            'event',
            'error',
            `trace length ${steps.length} exceeds maxSteps=${maxSteps}`,
            'event',
            '$',
            {
              code: 'E6001',
              id: `${this.envelope.name}.__max_steps`,
            },
          ),
        ]),
      };
    }

    const states: State[] = [init.value];
    const hashes: string[] = [init.hash!];
    const stepResults: TraceStepResult<State>[] = [];
    const allIssues: TransitionIssue[] = [...init.issues];
    let current = init.value;
    let ok = true;

    for (let i = 0; i < steps.length; i++) {
      const rawStep = steps[i];
      const hasEnvelope =
        isPlainObject(rawStep) &&
        'event' in rawStep &&
        !('type' in rawStep && Object.keys(rawStep).length > 2);
      const event = hasEnvelope ? (rawStep as { event: Event }).event : (rawStep as Event);
      const transition =
        hasEnvelope && typeof (rawStep as { transition?: unknown }).transition === 'string'
          ? (rawStep as { transition: string }).transition
          : undefined;

      const stepRes = this.apply(current, event, { transition, incremental });
      stepResults.push({
        index: i,
        ok: stepRes.ok,
        ...(stepRes.transition !== undefined ? { transition: stepRes.transition } : {}),
        ...(stepRes.before_hash !== undefined ? { before_hash: stepRes.before_hash } : {}),
        ...(stepRes.after_hash !== undefined ? { after_hash: stepRes.after_hash } : {}),
        ...(stepRes.stuttering !== undefined ? { stuttering: stepRes.stuttering } : {}),
        ...(stepRes.diff !== undefined ? { diff: stepRes.diff } : {}),
        ...(stepRes.afterState !== undefined ? { state: stepRes.afterState } : {}),
        issues: stepRes.issues,
      });
      allIssues.push(...stepRes.issues);
      if (!stepRes.ok || stepRes.afterState === undefined) {
        ok = false;
        if (stopOnError) break;
      } else {
        current = stepRes.afterState;
        states.push(current);
        hashes.push(stepRes.after_hash!);
      }
    }

    const sliced = sliceIssues(allIssues);
    ok = ok && sliced.errors.length === 0;
    return {
      ok,
      ...(states.length > 0
        ? { final_state: states[states.length - 1], final_hash: hashes[hashes.length - 1] }
        : {}),
      states,
      hashes,
      steps: stepResults,
      ...sliced,
    };
  }

  checkTrace(
    states: State[],
    steps: TraceStepInput<Event>[],
    options?: CheckTraceOptions,
  ): TraceResult<State> {
    const incremental = options?.incremental ?? true;
    const enforceDeterministicMatch = options?.enforceDeterministicMatch ?? true;
    if (states.length !== steps.length + 1) {
      return {
        ok: false,
        states: [],
        hashes: [],
        steps: [],
        ...sliceIssues([
          makeIssue(
            'event',
            'error',
            `checkTrace expects states.length === steps.length + 1 (got ${states.length} vs ${steps.length})`,
            'event',
            '$',
            { code: 'E6001', id: `${this.envelope.name}.__trace_length` },
          ),
        ]),
      };
    }

    const init = this.validateState(states[0]);
    if (!init.ok || init.value === undefined) {
      return { ok: false, states: [], hashes: [], steps: [], ...sliceIssues(init.issues) };
    }

    const outStates: State[] = [init.value];
    const hashes: string[] = [init.hash!];
    const stepResults: TraceStepResult<State>[] = [];
    const allIssues: TransitionIssue[] = [...init.issues];
    let ok = true;

    for (let i = 0; i < steps.length; i++) {
      const rawStep = steps[i];
      const hasEnvelope =
        isPlainObject(rawStep) &&
        'event' in rawStep &&
        !('type' in rawStep && Object.keys(rawStep).length > 2);
      const event = hasEnvelope ? (rawStep as { event: Event }).event : (rawStep as Event);
      const transition =
        hasEnvelope && typeof (rawStep as { transition?: unknown }).transition === 'string'
          ? (rawStep as { transition: string }).transition
          : undefined;

      const stepRes = this.check(states[i], event, states[i + 1], {
        transition,
        incremental,
        enforceDeterministicMatch,
      });
      stepResults.push({
        index: i,
        ok: stepRes.ok,
        ...(stepRes.transition !== undefined ? { transition: stepRes.transition } : {}),
        ...(stepRes.before_hash !== undefined ? { before_hash: stepRes.before_hash } : {}),
        ...(stepRes.after_hash !== undefined ? { after_hash: stepRes.after_hash } : {}),
        ...(stepRes.stuttering !== undefined ? { stuttering: stepRes.stuttering } : {}),
        ...(stepRes.diff !== undefined ? { diff: stepRes.diff } : {}),
        ...(stepRes.afterState !== undefined ? { state: stepRes.afterState } : {}),
        issues: stepRes.issues,
      });
      allIssues.push(...stepRes.issues);
      if (!stepRes.ok) ok = false;
      if (stepRes.afterState !== undefined) outStates.push(stepRes.afterState);
      if (stepRes.after_hash !== undefined) hashes.push(stepRes.after_hash);
    }

    const sliced = sliceIssues(allIssues);
    ok = ok && sliced.errors.length === 0;
    return {
      ok,
      ...(ok && outStates.length > 0
        ? { final_state: outStates[outStates.length - 1], final_hash: hashes[hashes.length - 1] }
        : {}),
      states: outStates,
      hashes,
      steps: stepResults,
      ...sliced,
    };
  }

  /**
   * 3-way identity-aware merge check between `left` and `right` relative to common ancestor `base`.
   */
  checkConcurrentMerge(
    base: State,
    left: State,
    right: State,
    options?: CheckConcurrentMergeOptions<State>,
  ): MergeCheckResult<State> {
    const policy: MergePolicy = options?.policy ?? 'disjoint_entity_merge';
    const incremental = options?.incremental ?? true;
    const baseRes = this.bindAndValidateSnapshot(base, 'before_state', false, incremental);
    const leftRes = this.bindAndValidateSnapshot(left, 'after_state', false, incremental);
    const rightRes = this.bindAndValidateSnapshot(right, 'after_state', false, incremental);
    const preIssues = sortTransitionIssues([
      ...baseRes.issues,
      ...leftRes.issues,
      ...rightRes.issues,
    ]);
    if (!baseRes.snap || !leftRes.snap || !rightRes.snap || hasErrorIssues(preIssues)) {
      return { ok: false, policy, conflicts: [], issues: preIssues };
    }

    if (policy === 'optimistic_serialize' && options?.expectedStateHash !== undefined) {
      if (baseRes.snap.hash !== options.expectedStateHash) {
        const msg = `optimistic_serialize expected base hash ${options.expectedStateHash} but observed ${baseRes.snap.hash}`;
        const conflict: MergeConflict = {
          kind: 'modify_modify',
          path: '$',
          decl_path: '$',
          base: baseRes.snap.hash,
          message: msg,
        };
        return {
          ok: false,
          policy,
          conflicts: [conflict],
          issues: sortTransitionIssues([
            ...preIssues,
            makeIssue('frame', 'error', msg, '$', '$', {
              code: 'E6001',
              id: `${this.envelope.name}.__optimistic_serialize`,
            }),
          ]),
        };
      }
    }

    if (policy === 'custom_domain_resolver' && options?.candidateMerged !== undefined) {
      const invRes = this.checkInvariants(base, options.candidateMerged, { incremental });
      return {
        ok: invRes.ok,
        policy,
        ...(invRes.afterState !== undefined
          ? { merged_state: invRes.afterState, merged_hash: invRes.after_hash }
          : {}),
        conflicts: [],
        issues: sortTransitionIssues([...preIssues, ...invRes.issues]),
      };
    }

    const idTypes = new Set(this.topoOrder);
    const conflicts: MergeConflict[] = [];
    const mergedEntitiesList: { type: string; key: string; targetPath: string }[] = [];

    const valuesNormEqual = (
      ty: IrType | undefined,
      v1: CoreValue | undefined,
      v2: CoreValue | undefined,
      idx1: SnapshotEntityIndex,
      idx2: SnapshotEntityIndex,
    ): boolean => {
      if (v1 === undefined && v2 === undefined) return true;
      if (v1 === undefined || v2 === undefined) return false;
      return (
        canonicalCoreValueToJson(
          normalizeCoreValueForIdentityDiff(v1, ty, this.stateTypes, idx1.byPath, true),
        ) ===
        canonicalCoreValueToJson(
          normalizeCoreValueForIdentityDiff(v2, ty, this.stateTypes, idx2.byPath, true),
        )
      );
    };

    const toHostPreview = (val: CoreValue | undefined, ty: IrType | undefined): unknown => {
      if (val === undefined) return undefined;
      return irCoreValueToHost(
        val,
        ty,
        this.stateTypes,
        this.stateBigIntPaths,
        ['$'],
        [],
        'frame',
        undefined,
        false,
      );
    };

    const encodeNormRefTag = (normVal: CoreValue, rawVal: CoreValue): CoreValue => {
      if (normVal.k === 'object') {
        const entries = new Map(normVal.entries);
        const idFlag = entries.get('__id_ref');
        if (idFlag?.k === 'bool' && idFlag.v === true) {
          const t = entries.get('type');
          const k = entries.get('key');
          if (t?.k === 'string' && k?.k === 'string') {
            return cv.str(`__DECL_ID_REF__:${JSON.stringify([t.v, k.v])}`);
          }
        }
      }
      return rawVal;
    };

    const tagRefsFromBranch = (
      val: CoreValue,
      ty: IrType | undefined,
      branchIdx: SnapshotEntityIndex,
    ): CoreValue => {
      if (!ty) return val;
      const baseTy = resolveBaseIrType(ty, this.stateTypes);
      if (ty.k === 'named' && ty.name === 'ref') {
        return encodeNormRefTag(
          normalizeCoreValueForIdentityDiff(val, ty, this.stateTypes, branchIdx.byPath),
          val,
        );
      }
      if (baseTy?.k === 'union') {
        const arm = unwrapUnionForValue(val, baseTy, this.stateTypes);
        return arm ? tagRefsFromBranch(val, arm, branchIdx) : val;
      }
      if (baseTy?.k === 'array' && val.k === 'array') {
        return cv.arr(val.items.map((it) => tagRefsFromBranch(it, baseTy.elem, branchIdx)));
      }
      if (baseTy?.k === 'map' && val.k === 'object') {
        return cv.obj(
          val.entries.map(([k, v]) => [k, tagRefsFromBranch(v, baseTy.val, branchIdx)]),
        );
      }
      if ((baseTy?.k === 'record' || baseTy?.k === 'isect') && val.k === 'object') {
        const rec = collectRecordMembersFromIrType(ty, this.stateTypes);
        const out: [string, CoreValue][] = [];
        for (const [k, v] of val.entries) {
          const mem = rec.members.get(k);
          if (mem?.kind === 'derived' || mem?.kind === 'hidden') continue;
          out.push([k, tagRefsFromBranch(v, mem?.type, branchIdx)]);
        }
        return cv.obj(out);
      }
      return val;
    };

    const resolveConflictChoice = (
      conflict: MergeConflict,
      lVal: CoreValue | undefined,
      rVal: CoreValue | undefined,
    ): CoreValue | undefined => {
      if (policy === 'custom_domain_resolver' && options?.customResolver) {
        const chosen = options.customResolver(conflict);
        if (chosen === undefined) return undefined;
        return irJsToCoreValue(chosen, undefined, this.stateTypes);
      }
      conflicts.push(conflict);
      return lVal ?? rVal;
    };

    const pickRefValue = (
      ty: IrType,
      vBase: CoreValue | undefined,
      vLeft: CoreValue | undefined,
      vRight: CoreValue | undefined,
      segsMerged: Seg[],
    ): CoreValue | undefined => {
      const nb = vBase
        ? normalizeCoreValueForIdentityDiff(vBase, ty, this.stateTypes, baseRes.snap!.index.byPath)
        : undefined;
      const nl = vLeft
        ? normalizeCoreValueForIdentityDiff(vLeft, ty, this.stateTypes, leftRes.snap!.index.byPath)
        : undefined;
      const nr = vRight
        ? normalizeCoreValueForIdentityDiff(
            vRight,
            ty,
            this.stateTypes,
            rightRes.snap!.index.byPath,
          )
        : undefined;
      const sb = nb ? coreValueToJson(nb) : 'undefined';
      const sl = nl ? coreValueToJson(nl) : 'undefined';
      const sr = nr ? coreValueToJson(nr) : 'undefined';
      const encode = (
        nv: CoreValue | undefined,
        rv: CoreValue | undefined,
      ): CoreValue | undefined => (nv && rv ? encodeNormRefTag(nv, rv) : rv);

      if (sb === sl && sb === sr) return encode(nl ?? nb, vLeft ?? vBase);
      if (sb !== sl && sb === sr) return encode(nl, vLeft);
      if (sb === sl && sb !== sr) return encode(nr, vRight);
      if (sl === sr) return encode(nl, vLeft);

      const dp = pathStr(segsMerged);
      const conflict: MergeConflict = {
        kind: 'modify_modify',
        field: String(segText(segsMerged[segsMerged.length - 1] ?? '$')),
        path: dp,
        decl_path: dp,
        base: toHostPreview(vBase, ty),
        left: toHostPreview(vLeft, ty),
        right: toHostPreview(vRight, ty),
        message: `conflicting concurrent ref updates at ${dp}`,
      };
      const picked = resolveConflictChoice(conflict, vLeft, vRight);
      if (picked === vLeft) return encode(nl, vLeft);
      if (picked === vRight) return encode(nr, vRight);
      return picked;
    };

    const buildOrderedKeys = (
      primary: string[],
      secondary: string[],
      baseKeys: string[],
    ): string[] => {
      const out: string[] = [];
      const seen = new Set<string>();
      for (const list of [primary, secondary, baseKeys]) {
        for (const k of list) {
          if (!seen.has(k)) {
            seen.add(k);
            out.push(k);
          }
        }
      }
      return out;
    };

    const mergeEntityObject = (
      entType: string,
      entKey: string,
      elemTy: IrType,
      vBase: CoreValue | undefined,
      vLeft: CoreValue | undefined,
      vRight: CoreValue | undefined,
      segsMerged: Seg[],
    ): CoreValue | undefined => {
      if (!vBase && vLeft && !vRight) return tagRefsFromBranch(vLeft, elemTy, leftRes.snap!.index);
      if (!vBase && !vLeft && vRight)
        return tagRefsFromBranch(vRight, elemTy, rightRes.snap!.index);
      if (!vBase && vLeft && vRight) {
        if (valuesNormEqual(elemTy, vLeft, vRight, leftRes.snap!.index, rightRes.snap!.index)) {
          return tagRefsFromBranch(vLeft, elemTy, leftRes.snap!.index);
        }
        const dp = pathStr(segsMerged);
        const conflict: MergeConflict = {
          kind: 'add_add',
          entity_type: entType,
          key: entKey,
          path: dp,
          decl_path: dp,
          left: toHostPreview(vLeft, elemTy),
          right: toHostPreview(vRight, elemTy),
          message: `concurrent conflicting additions of '${entType}' key ${JSON.stringify(entKey)}`,
        };
        const picked = resolveConflictChoice(conflict, vLeft, vRight);
        if (picked === vRight) return tagRefsFromBranch(vRight, elemTy, rightRes.snap!.index);
        return picked ? tagRefsFromBranch(picked, elemTy, leftRes.snap!.index) : undefined;
      }

      if (vBase?.k !== 'object' || vLeft?.k !== 'object' || vRight?.k !== 'object') {
        return vLeft ?? vRight ?? vBase;
      }
      const recInfo = collectRecordMembersFromIrType(elemTy, this.stateTypes);
      const mBase = new Map(vBase.entries);
      const mLeft = new Map(vLeft.entries);
      const mRight = new Map(vRight.entries);
      const fields = [...new Set([...mBase.keys(), ...mLeft.keys(), ...mRight.keys()])];
      const out: [string, CoreValue][] = [];

      for (const fName of fields) {
        const mem = recInfo.members.get(fName);
        if (mem?.kind === 'derived' || mem?.kind === 'hidden') continue;
        const fb = mBase.get(fName);
        const fl = mLeft.get(fName);
        const fr = mRight.get(fName);
        const fSegs: Seg[] = [...segsMerged, fName];
        const eqBL = valuesNormEqual(mem?.type, fb, fl, baseRes.snap!.index, leftRes.snap!.index);
        const eqBR = valuesNormEqual(mem?.type, fb, fr, baseRes.snap!.index, rightRes.snap!.index);

        if (eqBL && eqBR) {
          if (fb !== undefined)
            out.push([fName, tagRefsFromBranch(fl ?? fb, mem?.type, leftRes.snap!.index)]);
        } else if (!eqBL && eqBR) {
          if (fl !== undefined)
            out.push([fName, tagRefsFromBranch(fl, mem?.type, leftRes.snap!.index)]);
        } else if (eqBL && !eqBR) {
          if (fr !== undefined)
            out.push([fName, tagRefsFromBranch(fr, mem?.type, rightRes.snap!.index)]);
        } else if (valuesNormEqual(mem?.type, fl, fr, leftRes.snap!.index, rightRes.snap!.index)) {
          if (fl !== undefined)
            out.push([fName, tagRefsFromBranch(fl, mem?.type, leftRes.snap!.index)]);
        } else {
          const resolvedFTy = mem?.type ? resolveBaseIrType(mem.type, this.stateTypes) : undefined;
          if (resolvedFTy?.k === 'map' || resolvedFTy?.k === 'record') {
            const nested = mergeValues(mem?.type, fb, fl, fr, fSegs, fSegs, fSegs, fSegs);
            if (nested !== undefined) out.push([fName, nested]);
          } else {
            const dp = pathStr(fSegs);
            const conflict: MergeConflict = {
              kind: 'modify_modify',
              entity_type: entType,
              key: entKey,
              field: fName,
              path: dp,
              decl_path: dp,
              base: toHostPreview(fb, mem?.type),
              left: toHostPreview(fl, mem?.type),
              right: toHostPreview(fr, mem?.type),
              message: `conflicting concurrent updates to '${entType}'[${JSON.stringify(entKey)}].${fName}`,
            };
            const picked = resolveConflictChoice(conflict, fl, fr);
            if (picked !== undefined) {
              const branchSnap = picked === fr ? rightRes.snap! : leftRes.snap!;
              out.push([fName, tagRefsFromBranch(picked, mem?.type, branchSnap.index)]);
            }
          }
        }
      }
      return cv.obj(out);
    };

    const mergeEntityArray = (
      entType: string,
      elemTy: IrType,
      arrBase: CoreValue[],
      arrLeft: CoreValue[],
      arrRight: CoreValue[],
      segsBase: Seg[],
      segsLeft: Seg[],
      segsRight: Seg[],
      segsMerged: Seg[],
    ): CoreValue => {
      const mapList = (arr: CoreValue[], prefix: Seg[], snap: ValidatedSnapshot) => {
        const keys: string[] = [];
        const byKey = new Map<string, { val: CoreValue; ent?: IndexedEntity }>();
        for (let i = 0; i < arr.length; i++) {
          const ent = snap.index.byPath.get(pathStr([...prefix, i]));
          const k = ent?.key ?? `__idx_${i}`;
          keys.push(k);
          byKey.set(k, { val: arr[i], ent });
        }
        return { keys, byKey };
      };

      const mBase = mapList(arrBase, segsBase, baseRes.snap!);
      const mLeft = mapList(arrLeft, segsLeft, leftRes.snap!);
      const mRight = mapList(arrRight, segsRight, rightRes.snap!);

      const commonKeys = mBase.keys.filter((k) => mLeft.byKey.has(k) && mRight.byKey.has(k));
      const orderLeft = mLeft.keys.filter((k) => commonKeys.includes(k));
      const orderRight = mRight.keys.filter((k) => commonKeys.includes(k));
      const leftReordered = JSON.stringify(orderLeft) !== JSON.stringify(commonKeys);
      const rightReordered = JSON.stringify(orderRight) !== JSON.stringify(commonKeys);

      let orderedKeys: string[];
      if (
        leftReordered &&
        rightReordered &&
        JSON.stringify(orderLeft) !== JSON.stringify(orderRight)
      ) {
        const dp = pathStr(segsMerged);
        const conflict: MergeConflict = {
          kind: 'reorder',
          entity_type: entType,
          path: dp,
          decl_path: dp,
          left: orderLeft,
          right: orderRight,
          message: `concurrent conflicting reorder of '${entType}' array at ${dp}`,
        };
        resolveConflictChoice(conflict, undefined, undefined);
        orderedKeys = buildOrderedKeys(mLeft.keys, mRight.keys, mBase.keys);
      } else if (rightReordered && !leftReordered) {
        orderedKeys = buildOrderedKeys(mRight.keys, mLeft.keys, mBase.keys);
      } else {
        orderedKeys = buildOrderedKeys(mLeft.keys, mRight.keys, mBase.keys);
      }

      const itemsOut: CoreValue[] = [];
      let outIdx = 0;
      for (const k of orderedKeys) {
        const eb = mBase.byKey.get(k);
        const el = mLeft.byKey.get(k);
        const er = mRight.byKey.get(k);
        const sM: Seg[] = [...segsMerged, outIdx];
        const dp = pathStr(sM);

        if (eb && !el && !er) continue;
        if (eb && !el && er) {
          const modifiedRight = !valuesNormEqual(
            elemTy,
            eb.val,
            er.val,
            baseRes.snap!.index,
            rightRes.snap!.index,
          );
          if (!modifiedRight) continue;
          const conflict: MergeConflict = {
            kind: 'delete_modify',
            entity_type: entType,
            key: k,
            path: dp,
            decl_path: dp,
            base: toHostPreview(eb.val, elemTy),
            right: toHostPreview(er.val, elemTy),
            message: `left branch removed '${entType}' key ${JSON.stringify(k)} while right branch modified it`,
          };
          const picked = resolveConflictChoice(conflict, undefined, er.val);
          if (picked === undefined) continue;
          itemsOut.push(tagRefsFromBranch(picked, elemTy, rightRes.snap!.index));
          mergedEntitiesList.push({ type: entType, key: k, targetPath: dp });
          outIdx++;
          continue;
        }
        if (eb && el && !er) {
          const modifiedLeft = !valuesNormEqual(
            elemTy,
            eb.val,
            el.val,
            baseRes.snap!.index,
            leftRes.snap!.index,
          );
          if (!modifiedLeft) continue;
          const conflict: MergeConflict = {
            kind: 'delete_modify',
            entity_type: entType,
            key: k,
            path: dp,
            decl_path: dp,
            base: toHostPreview(eb.val, elemTy),
            left: toHostPreview(el.val, elemTy),
            message: `right branch removed '${entType}' key ${JSON.stringify(k)} while left branch modified it`,
          };
          const picked = resolveConflictChoice(conflict, el.val, undefined);
          if (picked === undefined) continue;
          itemsOut.push(tagRefsFromBranch(picked, elemTy, leftRes.snap!.index));
          mergedEntitiesList.push({ type: entType, key: k, targetPath: dp });
          outIdx++;
          continue;
        }

        const merged = mergeEntityObject(entType, k, elemTy, eb?.val, el?.val, er?.val, sM);
        if (merged !== undefined) {
          itemsOut.push(merged);
          mergedEntitiesList.push({ type: entType, key: k, targetPath: dp });
          outIdx++;
        }
      }
      return cv.arr(itemsOut);
    };

    const mergeValues = (
      ty: IrType | undefined,
      vBase: CoreValue | undefined,
      vLeft: CoreValue | undefined,
      vRight: CoreValue | undefined,
      segsBase: Seg[],
      segsLeft: Seg[],
      segsRight: Seg[],
      segsMerged: Seg[],
    ): CoreValue | undefined => {
      const resolvedTy = ty ? resolveBaseIrType(ty, this.stateTypes) : undefined;
      if (ty && ty.k === 'named' && ty.name === 'ref') {
        return pickRefValue(ty, vBase, vLeft, vRight, segsMerged);
      }
      if (resolvedTy && resolvedTy.k === 'union') {
        const hasRef = resolvedTy.arms.some(
          (a) =>
            findRefTargetTypeName(a, this.stateTypes) !== undefined ||
            (a.k === 'named' && a.name === 'ref'),
        );
        if (hasRef) return pickRefValue(resolvedTy, vBase, vLeft, vRight, segsMerged);
      }
      if (resolvedTy?.k === 'array') {
        const entName =
          resolvedTy.elem.k === 'named' && idTypes.has(resolvedTy.elem.name)
            ? resolvedTy.elem.name
            : undefined;
        if (entName) {
          return mergeEntityArray(
            entName,
            resolvedTy.elem,
            vBase?.k === 'array' ? vBase.items : [],
            vLeft?.k === 'array' ? vLeft.items : [],
            vRight?.k === 'array' ? vRight.items : [],
            segsBase,
            segsLeft,
            segsRight,
            segsMerged,
          );
        }
      }
      if (resolvedTy?.k === 'map') {
        const mB = new Map(vBase?.k === 'object' ? vBase.entries : []);
        const mL = new Map(vLeft?.k === 'object' ? vLeft.entries : []);
        const mR = new Map(vRight?.k === 'object' ? vRight.entries : []);
        const allKeys = [...new Set([...mB.keys(), ...mL.keys(), ...mR.keys()])].sort();
        const entries: [string, CoreValue][] = [];
        for (const mk of allKeys) {
          const vb = mB.get(mk);
          const vl = mL.get(mk);
          const vr = mR.get(mk);
          const sb = [...segsBase, mapKey(mk)];
          const sl = [...segsLeft, mapKey(mk)];
          const sr = [...segsRight, mapKey(mk)];
          const sm = [...segsMerged, mapKey(mk)];
          const dp = pathStr(sm);
          if (vb && !vl && !vr) continue;
          if (vb && !vl && vr) {
            if (valuesNormEqual(resolvedTy.val, vb, vr, baseRes.snap!.index, rightRes.snap!.index))
              continue;
            const c: MergeConflict = {
              kind: 'delete_modify',
              path: dp,
              decl_path: dp,
              base: toHostPreview(vb, resolvedTy.val),
              right: toHostPreview(vr, resolvedTy.val),
              message: `left branch deleted map key ${JSON.stringify(mk)} while right branch modified it`,
            };
            const picked = resolveConflictChoice(c, undefined, vr);
            if (picked !== undefined)
              entries.push([mk, tagRefsFromBranch(picked, resolvedTy.val, rightRes.snap!.index)]);
            continue;
          }
          if (vb && vl && !vr) {
            if (valuesNormEqual(resolvedTy.val, vb, vl, baseRes.snap!.index, leftRes.snap!.index))
              continue;
            const c: MergeConflict = {
              kind: 'delete_modify',
              path: dp,
              decl_path: dp,
              base: toHostPreview(vb, resolvedTy.val),
              left: toHostPreview(vl, resolvedTy.val),
              message: `right branch deleted map key ${JSON.stringify(mk)} while left branch modified it`,
            };
            const picked = resolveConflictChoice(c, vl, undefined);
            if (picked !== undefined)
              entries.push([mk, tagRefsFromBranch(picked, resolvedTy.val, leftRes.snap!.index)]);
            continue;
          }
          const m = mergeValues(resolvedTy.val, vb, vl, vr, sb, sl, sr, sm);
          if (m !== undefined) entries.push([mk, m]);
        }
        return cv.obj(entries);
      }

      if (ty && (resolvedTy?.k === 'record' || resolvedTy?.k === 'isect')) {
        const rec = collectRecordMembersFromIrType(ty, this.stateTypes);
        const oB = new Map(vBase?.k === 'object' ? vBase.entries : []);
        const oL = new Map(vLeft?.k === 'object' ? vLeft.entries : []);
        const oR = new Map(vRight?.k === 'object' ? vRight.entries : []);
        const keys = [...new Set([...oB.keys(), ...oL.keys(), ...oR.keys()])];
        const out: [string, CoreValue][] = [];
        for (const fName of keys) {
          const mem = rec.members.get(fName);
          if (mem?.kind === 'derived' || mem?.kind === 'hidden') continue;
          const fb = oB.get(fName);
          const fl = oL.get(fName);
          const fr = oR.get(fName);
          const sb = [...segsBase, fName];
          const sl = [...segsLeft, fName];
          const sr = [...segsRight, fName];
          const sm = [...segsMerged, fName];
          const eqBL = valuesNormEqual(mem?.type, fb, fl, baseRes.snap!.index, leftRes.snap!.index);
          const eqBR = valuesNormEqual(
            mem?.type,
            fb,
            fr,
            baseRes.snap!.index,
            rightRes.snap!.index,
          );

          if (eqBL && eqBR) {
            if (fb !== undefined)
              out.push([fName, tagRefsFromBranch(fl ?? fb, mem?.type, leftRes.snap!.index)]);
          } else if (!eqBL && eqBR) {
            if (fl !== undefined)
              out.push([fName, tagRefsFromBranch(fl, mem?.type, leftRes.snap!.index)]);
          } else if (eqBL && !eqBR) {
            if (fr !== undefined)
              out.push([fName, tagRefsFromBranch(fr, mem?.type, rightRes.snap!.index)]);
          } else if (
            valuesNormEqual(mem?.type, fl, fr, leftRes.snap!.index, rightRes.snap!.index)
          ) {
            if (fl !== undefined)
              out.push([fName, tagRefsFromBranch(fl, mem?.type, leftRes.snap!.index)]);
          } else {
            const nested = mergeValues(mem?.type, fb, fl, fr, sb, sl, sr, sm);
            if (nested !== undefined) out.push([fName, nested]);
          }
        }
        return cv.obj(out);
      }

      const eqBL = valuesNormEqual(ty, vBase, vLeft, baseRes.snap!.index, leftRes.snap!.index);
      const eqBR = valuesNormEqual(ty, vBase, vRight, baseRes.snap!.index, rightRes.snap!.index);
      if (eqBL && eqBR) return vLeft ?? vBase;
      if (!eqBL && eqBR) return vLeft;
      if (eqBL && !eqBR) return vRight;
      if (valuesNormEqual(ty, vLeft, vRight, leftRes.snap!.index, rightRes.snap!.index))
        return vLeft;

      const dp = pathStr(segsMerged);
      const conflict: MergeConflict = {
        kind: 'modify_modify',
        field: String(segText(segsMerged[segsMerged.length - 1] ?? '$')),
        path: dp,
        decl_path: dp,
        base: toHostPreview(vBase, ty),
        left: toHostPreview(vLeft, ty),
        right: toHostPreview(vRight, ty),
        message: `conflicting concurrent modifications at ${dp}`,
      };
      return resolveConflictChoice(conflict, vLeft, vRight);
    };

    const mergedRaw = mergeValues(
      this.stateRootType,
      baseRes.snap.boundCore,
      leftRes.snap.boundCore,
      rightRes.snap.boundCore,
      ['$'],
      ['$'],
      ['$'],
      ['$'],
    );
    if (!mergedRaw) {
      return { ok: false, policy, conflicts, issues: preIssues };
    }

    const preIndex = indexSnapshotEntities(
      mergedRaw,
      this.stateRootType,
      this.stateTypes,
      this.identitiesMap,
      this.topoOrder,
      this.envelope.name,
      'after_state',
    );
    const mergedLookup = new Map<string, string>();
    for (const [tName, tMap] of preIndex.byType) {
      for (const [k, ent] of tMap) mergedLookup.set(`${tName}\0${k}`, ent.path);
    }
    for (const item of mergedEntitiesList) {
      if (!mergedLookup.has(`${item.type}\0${item.key}`)) {
        mergedLookup.set(`${item.type}\0${item.key}`, item.targetPath);
      }
    }

    const resolveTaggedRefs = (val: CoreValue): CoreValue => {
      switch (val.k) {
        case 'string': {
          const prefix = '__DECL_ID_REF__:';
          if (val.v.startsWith(prefix)) {
            const [t, k] = JSON.parse(val.v.slice(prefix.length)) as [string, string];
            const foundPath = mergedLookup.get(`${t}\0${k}`);
            return cv.str(foundPath ?? `$.__deleted_entity.${t}[${JSON.stringify(k)}]`);
          }
          return val;
        }
        case 'array':
          return cv.arr(val.items.map(resolveTaggedRefs));
        case 'object':
          return cv.obj(val.entries.map(([k, v]) => [k, resolveTaggedRefs(v)]));
        default:
          return val;
      }
    };

    const mergedClean = prepareCandidateForStateModel(
      resolveTaggedRefs(mergedRaw),
      this.stateRootType,
      this.stateTypes,
    );
    const invRes = this.checkInvariants(base, mergedClean as unknown as State, { incremental });

    const issues: TransitionIssue[] = [...preIssues, ...invRes.issues];
    if (conflicts.length > 0 && policy === 'disjoint_entity_merge') {
      for (const c of conflicts) {
        issues.push(
          makeIssue('frame', 'error', c.message, c.path, c.decl_path, {
            code: 'E6001',
            id: `${this.envelope.name}.__merge_conflict`,
            ...(c.entity_type && c.key ? { entity: { type: c.entity_type, key: c.key } } : {}),
          }),
        );
      }
    }
    const finalIssues = sortTransitionIssues(issues);
    const ok = conflicts.length === 0 && invRes.ok && !hasErrorIssues(finalIssues);
    return {
      ok,
      policy,
      ...(invRes.afterState !== undefined
        ? { merged_state: invRes.afterState, merged_hash: invRes.after_hash }
        : {}),
      conflicts,
      issues: finalIssues,
    };
  }

  // ---------------- Pure host adapters (§5.2) ----------------

  toReducer(transitionName?: string): (state: State, event: Event) => State {
    return (state: State, event: Event): State => {
      const res = this.apply(state, event, { transition: transitionName });
      if (!res.ok || res.afterState === undefined) {
        throw new TransitionError(res.issues);
      }
      return res.afterState;
    };
  }

  toSafeReducer(transitionName?: string): (state: State, event: Event) => TransitionResult<State> {
    return (state: State, event: Event): TransitionResult<State> => {
      return this.apply(state, event, { transition: transitionName });
    };
  }

  toGuard(transitionName?: string): {
    (input: { context: State; event: Event }): boolean;
    (context: { state: State }, event: Event): boolean;
    (state: State, event: Event): boolean;
  } {
    return (
      arg1: { context: State; event: Event } | { state: State } | State,
      arg2?: Event,
    ): boolean => {
      let state: State;
      let event: Event;
      if (arg2 !== undefined) {
        state =
          isPlainObject(arg1) && 'state' in arg1 && Object.keys(arg1).length === 1
            ? arg1.state
            : (arg1 as State);
        event = arg2;
      } else if (isPlainObject(arg1) && 'context' in arg1 && 'event' in arg1) {
        state = arg1.context;
        event = arg1.event;
      } else {
        return false;
      }

      const bRes = this.bindAndValidateSnapshot(state, 'before_state', false, true);
      if (!bRes.snap || hasErrorIssues(bRes.issues)) return false;
      const evRes = this.resolveTransitionAndEvent(event, transitionName);
      if (!evRes.tr || hasErrorIssues(evRes.issues)) return false;
      const tr = evRes.tr;
      if (!tr.preconditionModel) return true;
      const inputs: Record<string, CoreValue> = { before: bRes.snap.boundCore };
      if (evRes.boundEvent !== undefined) inputs.event = evRes.boundEvent;
      if (tr.includeBeforeEntitiesInPre) {
        inputs.before_entities = buildEntitiesMapCoreValue(
          bRes.snap.index,
          this.topoOrder,
          this.stateTypes,
          'before',
        );
      }
      const res = evalModel(tr.preconditionModel, inputs, ['__result']);
      return (
        res.ok &&
        !hasErrorIssues(
          res.diagnostics.map((d) => coreDiagToPhaseIssue(d, 'precondition', '__result', 'before')),
        )
      );
    };
  }

  wrapUpdater(
    updater: ((before: State) => State) | ((before: State, event: Event) => State),
    options?: { transition?: string; event?: Event },
  ): (before: State, event?: Event) => State {
    return (before: State, eventArg?: Event): State => {
      const ev = eventArg !== undefined ? eventArg : options?.event;
      const candidate =
        updater.length >= 2 || ev !== undefined
          ? updater(before, ev as Event)
          : (updater as (b: State) => State)(before);
      if (options?.transition !== undefined || ev !== undefined) {
        const res = this.check(before, ev as Event, candidate, {
          transition: options?.transition,
          enforceDeterministicMatch: false,
        });
        if (!res.ok || res.afterState === undefined) throw new TransitionError(res.issues);
        return res.afterState;
      }
      const res = this.checkInvariants(before, candidate);
      if (!res.ok || res.afterState === undefined) throw new TransitionError(res.issues);
      return res.afterState;
    };
  }
}

export function toReducer<State, Event>(
  compiled: CompiledTransition<State, Event>,
  transitionName?: string,
): (state: State, event: Event) => State {
  return compiled.toReducer(transitionName);
}

export function toSafeReducer<State, Event>(
  compiled: CompiledTransition<State, Event>,
  transitionName?: string,
): (state: State, event: Event) => TransitionResult<State> {
  return compiled.toSafeReducer(transitionName);
}

export function toGuard<State, Event>(
  compiled: CompiledTransition<State, Event>,
  transitionName?: string,
) {
  return compiled.toGuard(transitionName);
}

export function wrapUpdater<State, Event>(
  compiled: CompiledTransition<State, Event>,
  updater: ((before: State) => State) | ((before: State, event: Event) => State),
  options?: { transition?: string; event?: Event },
): (before: State, event?: Event) => State {
  return compiled.wrapUpdater(updater, options);
}

// ---------------- `compileTransition` ----------------

function resolveEventTypeForDispatch(
  tr: IrTransitionDef,
  rewriteEvtType: (t: IrType) => IrType,
  fallbackEventType: IrType,
): IrType | undefined {
  if (tr.event_type) return rewriteEvtType(tr.event_type);
  if (tr.tag_field && tr.tag_value) {
    return {
      k: 'record',
      open: true,
      members: [{ m: 'required', name: tr.tag_field, type: { k: 'lit', value: tr.tag_value } }],
    };
  }
  return fallbackEventType.k === 'named' || tr.event_type !== undefined
    ? fallbackEventType
    : undefined;
}

function monotonicOpForDirection(dir: MonotonicDirection): string {
  switch (dir) {
    case 'non_decreasing':
      return '>=';
    case 'strictly_increasing':
      return '>';
    case 'non_increasing':
      return '<=';
    case 'strictly_decreasing':
      return '<';
  }
}

export function compileTransition<State = any, Event = any>(
  envelopeOrJson: TransitionIrEnvelope | string,
  options?: {
    allowExtensions?: string[];
    stateBigIntPaths?: Set<string>;
    eventBigIntPaths?: Set<string>;
    strictJsSafeInt?: boolean;
  },
): CompiledTransition<State, Event> {
  let parsedEnv: TransitionIrEnvelope;
  if (typeof envelopeOrJson === 'string') {
    const p = parseTransitionIr(envelopeOrJson, options);
    if (!p.ok || !p.envelope) throw new TransitionError(p.diagnostics);
    parsedEnv = p.envelope;
  } else {
    const irIssues = validateTransitionIr(envelopeOrJson, options);
    if (hasErrorIssues(irIssues)) throw new TransitionError(irIssues);
    parsedEnv = canonicalizeTransitionEnvelope(envelopeOrJson);
  }

  const compileIssues: TransitionIssue[] = [];
  const stateInfo = extractRootModelInfo(parsedEnv.state_model, parsedEnv.state_type);
  if (!stateInfo) {
    compileIssues.push(
      makeIssue(
        'compile',
        'error',
        `state_type '${parsedEnv.state_type}' could not be resolved in state_model`,
        '$.state_type',
        '$',
        { code: 'E4001' },
      ),
    );
    throw new TransitionError(sortTransitionIssues(compileIssues));
  }

  const stateRes = compileModel(stateInfo.normalizedEnvelope, {
    allowExtensions: options?.allowExtensions,
  });
  if (!stateRes.ok || !stateRes.model) {
    for (const d of stateRes.diagnostics) {
      compileIssues.push(coreDiagToPhaseIssue(d, 'compile', stateInfo.stripRoot, undefined));
    }
    throw new TransitionError(sortTransitionIssues(compileIssues));
  }

  const eventInfo = parsedEnv.event_model ? extractRootModelInfo(parsedEnv.event_model) : undefined;
  let eventModel: CompiledModel | undefined;
  if (parsedEnv.event_model) {
    if (!eventInfo) {
      compileIssues.push(
        makeIssue(
          'compile',
          'error',
          'event_model must declare a root type or input',
          '$.event_model',
          '$',
          {
            code: 'E4001',
          },
        ),
      );
      throw new TransitionError(sortTransitionIssues(compileIssues));
    }
    const evRes = compileModel(eventInfo.normalizedEnvelope, {
      allowExtensions: options?.allowExtensions,
    });
    if (!evRes.ok || !evRes.model) {
      for (const d of evRes.diagnostics) {
        compileIssues.push(coreDiagToPhaseIssue(d, 'compile', eventInfo.stripRoot, undefined));
      }
      throw new TransitionError(sortTransitionIssues(compileIssues));
    }
    eventModel = evRes.model;
  }

  const { baseDecls, eventRenameMap } = mergeSharedDecls(
    stateInfo.decls,
    eventInfo?.decls ?? [],
    parsedEnv.diagnostics,
  );
  const diagNames = collectDiagnosticNames(baseDecls);
  const rewriteEvtType = (t: IrType): IrType => rewriteTypeRefs(t, eventRenameMap);
  const defaultEventRootType: IrType = eventInfo
    ? rewriteEvtType(eventInfo.rootType)
    : { k: 'record', members: [], open: true };

  const {
    specs: identitiesMap,
    topoOrder,
    issues: idIssues,
  } = validateAndOrderIdentities(parsedEnv.identities, stateInfo.types);
  compileIssues.push(...idIssues);
  if (hasErrorIssues(compileIssues)) {
    throw new TransitionError(sortTransitionIssues(compileIssues));
  }
  const idTypes = new Set(topoOrder);

  // Build StateView, EntityView, CandidateView, DiffView
  const stateViews = buildViewIrTypes(
    'state',
    '__SV_',
    stateInfo.decls,
    stateInfo.types,
    stateRes.model,
    idTypes,
  );
  const entityViews = buildViewIrTypes(
    'entity',
    '__Ent_',
    stateInfo.decls,
    stateInfo.types,
    stateRes.model,
    idTypes,
    stateViews.rewriteType,
  );
  const candViews = buildViewIrTypes(
    'candidate',
    '__Cand_',
    stateInfo.decls,
    stateInfo.types,
    stateRes.model,
    idTypes,
  );
  const { decls: diffDecls, diffRootType } = buildDiffRootIrDecls(topoOrder);
  const stateViewRootIr = stateViews.rewriteType(stateInfo.rootType);
  const candRootIr = candViews.rewriteType(stateInfo.rootType);
  const beforeEntitiesMapIr = buildEntitiesMapIrType(topoOrder, entityViews.mapName);
  const afterEntitiesMapIr = buildEntitiesMapIrType(topoOrder, entityViews.mapName);

  // Compile entity_invariants
  const compiledEntityInvariants: CompiledEntityInvariantRuntime[] = [];
  for (let i = 0; i < parsedEnv.entity_invariants.length; i++) {
    const ei = parsedEnv.entity_invariants[i];
    if (!identitiesMap.has(ei.type)) {
      compileIssues.push(
        makeIssue(
          'compile',
          'error',
          `entity_invariant '${ei.name}' references undeclared identity type '${ei.type}'`,
          `$.entity_invariants[${i}].type`,
          '$',
          { code: 'E4001' },
        ),
      );
      continue;
    }
    const targetIr = stateInfo.types.get(ei.type)!;
    const recInfo = collectRecordMembersFromIrType(targetIr, stateInfo.types);

    if (ei.kind === 'immutable') {
      for (const f of ei.fields) {
        if (!recInfo.members.has(f)) {
          compileIssues.push(
            makeIssue(
              'compile',
              'error',
              `immutable field '${f}' does not exist on entity '${ei.type}'`,
              `$.entity_invariants[${i}].fields`,
              '$',
              { code: 'E4001' },
            ),
          );
        }
      }
      let diagModel: CompiledModel | undefined;
      if (ei.tail) {
        const entRef: IrType = { k: 'named', name: entityViews.mapName(ei.type), args: [] };
        const res = compileSyntheticPhaseModel(
          [
            ...baseDecls,
            ...stateViews.viewDecls,
            ...entityViews.viewDecls,
            { d: 'input', name: 'before', type: stateViewRootIr },
            { d: 'input', name: 'after', type: stateViewRootIr },
            { d: 'input', name: 'before_entity', type: entRef },
            { d: 'input', name: 'after_entity', type: entRef },
            { d: 'input', name: 'entity_key', type: { k: 'prim', name: 'string' } },
            {
              d: 'output',
              name: '__result',
              type: {
                k: 'record',
                open: false,
                members: [
                  {
                    m: 'assert',
                    name: ei.name,
                    cond: { e: 'lit', value: { k: 'bool', v: false } },
                    tail: ei.tail,
                  },
                ],
              },
              expr: { e: 'obj', entries: [] },
            },
          ],
          `__imm_${ei.name}`,
        );
        compileIssues.push(...res.issues);
        diagModel = res.model;
      }
      compiledEntityInvariants.push({ kind: 'immutable', spec: ei, diagModel });
      continue;
    }

    if (ei.kind === 'monotonic') {
      const mem = recInfo.members.get(ei.field);
      if (!mem) {
        compileIssues.push(
          makeIssue(
            'compile',
            'error',
            `monotonic field '${ei.field}' does not exist on entity '${ei.type}'`,
            `$.entity_invariants[${i}].field`,
            '$',
            { code: 'E4001' },
          ),
        );
        continue;
      }
      const fieldTy =
        mem.type ?? resolveDerivedFieldTypeFromModel(stateRes.model, ei.type, ei.field);
      if (!fieldTy || !isNumericOrQuantityIr(fieldTy, stateInfo.types)) {
        compileIssues.push(
          makeIssue(
            'compile',
            'error',
            `monotonic field '${ei.type}.${ei.field}' must have int, float, or quantity type`,
            `$.entity_invariants[${i}].field`,
            '$',
            { code: 'E4001' },
          ),
        );
        continue;
      }
      const entRef: IrType = { k: 'named', name: entityViews.mapName(ei.type), args: [] };
      const op = monotonicOpForDirection(ei.direction);
      const cmpCond: IrExpr = {
        e: 'bin',
        op,
        l: { e: 'member', x: { e: 'name', name: 'after_entity' }, name: ei.field },
        r: { e: 'member', x: { e: 'name', name: 'before_entity' }, name: ei.field },
      };
      const monoRes = compileSyntheticPhaseModel(
        [
          ...baseDecls,
          ...stateViews.viewDecls,
          ...entityViews.viewDecls,
          { d: 'input', name: 'before_entity', type: entRef },
          { d: 'input', name: 'after_entity', type: entRef },
          { d: 'input', name: 'entity_key', type: { k: 'prim', name: 'string' } },
          {
            d: 'output',
            name: '__result',
            type: {
              k: 'record',
              open: false,
              members: [
                {
                  m: 'assert',
                  name: ei.name,
                  cond: cmpCond,
                  ...(ei.tail ? { tail: ei.tail } : {}),
                },
              ],
            },
            expr: { e: 'obj', entries: [] },
          },
        ],
        `__mono_${ei.name}`,
      );
      compileIssues.push(...monoRes.issues);
      if (monoRes.model) {
        compiledEntityInvariants.push({
          kind: 'monotonic',
          spec: ei,
          model: monoRes.model,
          reflexive: ei.direction === 'non_decreasing' || ei.direction === 'non_increasing',
        });
      }
      continue;
    }

    // on_matched / on_added / on_removed
    const rewrittenCond = rewriteStage3Expr(ei.cond);
    const rewrittenTail: IrElseTail | undefined = ei.tail
      ? ei.tail.t === 'inline'
        ? {
            t: 'inline',
            severity: ei.tail.severity,
            template: ei.tail.template.map((p) =>
              p.k === 'expr' ? { k: 'expr', expr: rewriteStage3Expr(p.expr) } : p,
            ),
          }
        : { t: 'ref', name: ei.tail.name, args: ei.tail.args.map(rewriteStage3Expr) }
      : undefined;
    const free = membersFreeNames([
      {
        m: 'assert',
        name: ei.name,
        cond: rewrittenCond,
        ...(rewrittenTail ? { tail: rewrittenTail } : {}),
      },
    ]);
    const includeEntities = free.has('before_entities') || free.has('after_entities');
    const includeDiff = free.has('diff');
    const needsRefContext = irTypeContainsRef(targetIr, stateInfo.types);
    const includeBefore =
      ei.kind !== 'on_added' && (free.has('before') || includeEntities || needsRefContext);
    const includeAfter =
      ei.kind !== 'on_removed' && (free.has('after') || includeEntities || needsRefContext);
    const localOnly =
      !free.has('$referrers') &&
      !free.has('before') &&
      !free.has('after') &&
      !free.has('before_entities') &&
      !free.has('after_entities') &&
      !free.has('diff');

    const entRef: IrType = { k: 'named', name: entityViews.mapName(ei.type), args: [] };
    const phaseDecls: IrDecl[] = [
      ...baseDecls,
      ...stateViews.viewDecls,
      ...entityViews.viewDecls,
      ...diffDecls,
    ];
    if (ei.kind !== 'on_added') {
      if (includeBefore) phaseDecls.push({ d: 'input', name: 'before', type: stateViewRootIr });
      phaseDecls.push({ d: 'input', name: 'before_entity', type: entRef });
    }
    if (ei.kind !== 'on_removed') {
      if (includeAfter) phaseDecls.push({ d: 'input', name: 'after', type: stateViewRootIr });
      phaseDecls.push({ d: 'input', name: 'after_entity', type: entRef });
    }
    phaseDecls.push({ d: 'input', name: 'entity_key', type: { k: 'prim', name: 'string' } });
    if (ei.kind === 'on_matched') {
      phaseDecls.push({ d: 'input', name: 'moved', type: { k: 'prim', name: 'bool' } });
      phaseDecls.push({
        d: 'input',
        name: 'modified_fields',
        type: { k: 'array', elem: { k: 'prim', name: 'string' } },
      });
    }
    if (includeEntities) {
      phaseDecls.push({ d: 'input', name: 'before_entities', type: beforeEntitiesMapIr });
      phaseDecls.push({ d: 'input', name: 'after_entities', type: afterEntitiesMapIr });
    }
    if (includeDiff) {
      phaseDecls.push({ d: 'input', name: 'diff', type: diffRootType });
    }
    phaseDecls.push({
      d: 'output',
      name: '__result',
      type: {
        k: 'record',
        open: false,
        members: [
          {
            m: 'assert',
            name: ei.name,
            cond: rewrittenCond,
            ...(rewrittenTail ? { tail: rewrittenTail } : {}),
          },
        ],
      },
      expr: { e: 'obj', entries: [] },
    });

    const predRes = compileSyntheticPhaseModel(phaseDecls, `__ent_${ei.kind}_${ei.name}`);
    compileIssues.push(...predRes.issues);
    if (predRes.model) {
      compiledEntityInvariants.push({
        kind: 'predicate',
        spec: { ...ei, cond: rewrittenCond, ...(rewrittenTail ? { tail: rewrittenTail } : {}) },
        model: predRes.model,
        localOnly,
        includeEntities,
        includeDiff,
        includeBefore: ei.kind !== 'on_added' && includeBefore,
        includeAfter: ei.kind !== 'on_removed' && includeAfter,
      });
    }
  }

  // Union dispatch arm disjointness check (E4013 / E4014)
  if (parsedEnv.transitions.length > 1) {
    const dispatchArms: IrType[] = [];
    const seenTagPairs = new Set<string>();
    for (let i = 0; i < parsedEnv.transitions.length; i++) {
      const tr = parsedEnv.transitions[i];
      if (tr.tag_field && tr.tag_value) {
        const tk = `${tr.tag_field}:${encScalar(tr.tag_value)}`;
        if (seenTagPairs.has(tk)) {
          compileIssues.push(
            makeIssue(
              'compile',
              'error',
              `overlapping dispatch tag ${tk} on transition '${tr.name}'`,
              `$.transitions[${i}]`,
              '$',
              { code: 'E4013' },
            ),
          );
        }
        seenTagPairs.add(tk);
      }
      if (tr.event_type) {
        dispatchArms.push(rewriteEvtType(tr.event_type));
      } else if (tr.tag_field && tr.tag_value) {
        dispatchArms.push({
          k: 'record',
          open: false,
          members: [{ m: 'required', name: tr.tag_field, type: { k: 'lit', value: tr.tag_value } }],
        });
      }
    }
    if (dispatchArms.length > 1) {
      const unionRes = compileSyntheticPhaseModel(
        [
          ...baseDecls,
          { d: 'type', name: '__EventDispatchUnion', type: { k: 'union', arms: dispatchArms } },
        ],
        '__dispatch_union',
      );
      compileIssues.push(...unionRes.issues);
    }
  }

  // Compile transitions
  const compiledTransitions = new Map<string, CompiledTransitionRuntime>();
  for (let i = 0; i < parsedEnv.transitions.length; i++) {
    const tr = parsedEnv.transitions[i];
    const resolvedDispatchTy = resolveEventTypeForDispatch(
      tr,
      rewriteEvtType,
      defaultEventRootType,
    );
    const trEventIr = resolvedDispatchTy ?? defaultEventRootType;

    let trEventModel: CompiledModel | undefined;
    if (tr.event_type) {
      const armRes = compileSyntheticPhaseModel(
        [...baseDecls, { d: 'input', name: '__event', type: rewriteEvtType(tr.event_type) }],
        `__event_${tr.name}`,
      );
      compileIssues.push(...armRes.issues);
      trEventModel = armRes.model;
    }

    const preMembers = rewriteStage3Members(tr.preconditions);
    const compExpr = tr.compute ? rewriteStage3Expr(tr.compute) : undefined;
    const postMembers = rewriteStage3Members(tr.postconditions);
    const preFree = membersFreeNames(preMembers);
    const compFree = new Set<string>();
    if (compExpr) collectExprFreeNames(compExpr, new Set(), compFree);
    const postFree = membersFreeNames(postMembers);

    const includeBeforeEntitiesInPre = preFree.has('before_entities');
    const includeBeforeEntitiesInCompute = compFree.has('before_entities');
    const includeEntitiesInPost = postFree.has('before_entities') || postFree.has('after_entities');
    const includeDiffInPost = postFree.has('diff');

    let preconditionModel: CompiledModel | undefined;
    if (preMembers.length > 0) {
      const preDecls: IrDecl[] = [
        ...baseDecls,
        ...stateViews.viewDecls,
        ...entityViews.viewDecls,
        { d: 'input', name: 'before', type: stateViewRootIr },
        { d: 'input', name: 'event', type: trEventIr },
      ];
      if (includeBeforeEntitiesInPre) {
        preDecls.push({ d: 'input', name: 'before_entities', type: beforeEntitiesMapIr });
      }
      preDecls.push({
        d: 'output',
        name: '__result',
        type: { k: 'record', open: false, members: preMembers },
        expr: { e: 'obj', entries: [] },
      });
      const res = compileSyntheticPhaseModel(preDecls, `__pre_${tr.name}`);
      compileIssues.push(...res.issues);
      preconditionModel = res.model;
    }

    let computeModel: CompiledModel | undefined;
    if (compExpr) {
      const compDecls: IrDecl[] = [
        ...baseDecls,
        ...stateViews.viewDecls,
        ...candViews.viewDecls,
        ...entityViews.viewDecls,
        { d: 'input', name: 'before', type: stateViewRootIr },
        { d: 'input', name: 'event', type: trEventIr },
      ];
      if (includeBeforeEntitiesInCompute) {
        compDecls.push({ d: 'input', name: 'before_entities', type: beforeEntitiesMapIr });
      }
      compDecls.push({
        d: 'output',
        name: '__result',
        type: candRootIr,
        expr: compExpr,
      });
      const res = compileSyntheticPhaseModel(compDecls, `__compute_${tr.name}`);
      compileIssues.push(...res.issues);
      computeModel = res.model;
    }

    // Frame mutable entity rules validation & keys_expr compilation
    const mutableRules: CompiledMutableRuleRuntime[] = [];
    if (tr.frame) {
      for (const nameList of [
        tr.frame.allow_add,
        tr.frame.forbid_add,
        tr.frame.allow_remove,
        tr.frame.forbid_remove,
      ]) {
        for (const tName of nameList ?? []) {
          if (!identitiesMap.has(tName)) {
            compileIssues.push(
              makeIssue(
                'compile',
                'error',
                `frame policy in '${tr.name}' references undeclared identity type '${tName}'`,
                `$.transitions[${i}].frame`,
                '$',
                { code: 'E4001' },
              ),
            );
          }
        }
      }
      for (const mr of tr.frame.mutable_entities ?? []) {
        if (!identitiesMap.has(mr.type)) {
          compileIssues.push(
            makeIssue(
              'compile',
              'error',
              `frame.mutable_entities in '${tr.name}' references undeclared identity type '${mr.type}'`,
              `$.transitions[${i}].frame`,
              '$',
              { code: 'E4001' },
            ),
          );
          mutableRules.push({ type: mr.type });
          continue;
        }
        let keysModel: CompiledModel | undefined;
        if (mr.keys_expr) {
          const ke = rewriteStage3Expr(mr.keys_expr);
          const keysRes = compileSyntheticPhaseModel(
            [
              ...baseDecls,
              ...stateViews.viewDecls,
              ...entityViews.viewDecls,
              { d: 'input', name: 'before', type: stateViewRootIr },
              { d: 'input', name: 'event', type: trEventIr },
              { d: 'input', name: 'before_entities', type: beforeEntitiesMapIr },
              {
                d: 'output',
                name: '__keys',
                type: {
                  k: 'union',
                  arms: [
                    { k: 'prim', name: 'string' },
                    { k: 'array', elem: { k: 'prim', name: 'string' } },
                  ],
                },
                expr: ke,
              },
            ],
            `__frame_keys_${tr.name}_${mr.type}`,
          );
          compileIssues.push(...keysRes.issues);
          keysModel = keysRes.model;
        }
        mutableRules.push({
          type: mr.type,
          keysModel,
          ...(mr.fields ? { fields: new Set(mr.fields) } : {}),
        });
      }
    }

    let postconditionModel: CompiledModel | undefined;
    if (postMembers.length > 0) {
      const postDecls: IrDecl[] = [
        ...baseDecls,
        ...stateViews.viewDecls,
        ...entityViews.viewDecls,
        ...diffDecls,
        { d: 'input', name: 'before', type: stateViewRootIr },
        { d: 'input', name: 'after', type: stateViewRootIr },
        { d: 'input', name: 'event', type: trEventIr },
      ];
      if (includeEntitiesInPost) {
        postDecls.push({ d: 'input', name: 'before_entities', type: beforeEntitiesMapIr });
        postDecls.push({ d: 'input', name: 'after_entities', type: afterEntitiesMapIr });
      }
      if (includeDiffInPost) {
        postDecls.push({ d: 'input', name: 'diff', type: diffRootType });
      }
      postDecls.push({
        d: 'output',
        name: '__result',
        type: { k: 'record', open: false, members: postMembers },
        expr: { e: 'obj', entries: [] },
      });
      const res = compileSyntheticPhaseModel(postDecls, `__post_${tr.name}`);
      compileIssues.push(...res.issues);
      postconditionModel = res.model;
    }

    compiledTransitions.set(tr.name, {
      def: {
        ...tr,
        preconditions: preMembers,
        ...(compExpr ? { compute: compExpr } : {}),
        postconditions: postMembers,
      },
      eventModel: trEventModel,
      preconditionModel,
      computeModel,
      postconditionModel,
      frame: tr.frame,
      mutableRules,
      includeBeforeEntitiesInPre,
      includeBeforeEntitiesInCompute,
      includeEntitiesInPost,
      includeDiffInPost,
    });
  }

  // Compile global state_invariants
  let compiledStateInvariant: CompiledStateInvariantRuntime | undefined;
  if (parsedEnv.state_invariants.length > 0) {
    const siMembers = rewriteStage3Members(parsedEnv.state_invariants);
    const siFree = membersFreeNames(siMembers);
    const includeEntities = siFree.has('before_entities') || siFree.has('after_entities');
    const includeDiff = siFree.has('diff');
    const siDecls: IrDecl[] = [
      ...baseDecls,
      ...stateViews.viewDecls,
      ...entityViews.viewDecls,
      ...diffDecls,
      { d: 'input', name: 'before', type: stateViewRootIr },
      { d: 'input', name: 'after', type: stateViewRootIr },
    ];
    if (includeEntities) {
      siDecls.push({ d: 'input', name: 'before_entities', type: beforeEntitiesMapIr });
      siDecls.push({ d: 'input', name: 'after_entities', type: afterEntitiesMapIr });
    }
    if (includeDiff) {
      siDecls.push({ d: 'input', name: 'diff', type: diffRootType });
    }
    siDecls.push({
      d: 'output',
      name: '__result',
      type: { k: 'record', open: false, members: siMembers },
      expr: { e: 'obj', entries: [] },
    });
    const siRes = compileSyntheticPhaseModel(siDecls, '__state_invariants');
    compileIssues.push(...siRes.issues);
    if (siRes.model) {
      compiledStateInvariant = { model: siRes.model, includeEntities, includeDiff };
    }
  }

  if (hasErrorIssues(compileIssues)) {
    throw new TransitionError(sortTransitionIssues(compileIssues));
  }

  return new CompiledTransition<State, Event>({
    envelope: parsedEnv,
    stateModel: stateRes.model,
    eventModel,
    stateWrapperKey: stateInfo.wrapperKey,
    stateStripRoot: stateInfo.stripRoot,
    stateRootType: stateInfo.rootType,
    stateTypes: stateInfo.types,
    eventWrapperKey: eventInfo?.wrapperKey,
    eventStripRoot: eventInfo?.stripRoot,
    eventRootType: eventInfo?.rootType,
    eventTypes: eventInfo?.types ?? new Map(),
    stateBigIntPaths: options?.stateBigIntPaths ?? new Set(),
    eventBigIntPaths: options?.eventBigIntPaths ?? new Set(),
    strictJsSafeInt: options?.strictJsSafeInt ?? false,
    identitiesMap,
    topoOrder,
    entityInvariants: compiledEntityInvariants,
    transitions: compiledTransitions,
    stateInvariant: compiledStateInvariant,
    diagNames,
  });
}

// ---------------- Typed `Transition.*` DSL & DeepExpr Proxy ----------------

type DeepExprField<T> = 0 extends 1 & T
  ? SchemaExpr<any> & {
      readonly [key: string]: DeepExpr<any>;
      readonly [index: number]: DeepExpr<any>;
    }
  : [NonNullable<T>] extends [RefPath<any>]
    ? SchemaExpr<T>
    : [NonNullable<T>] extends [string | number | bigint | boolean | null | undefined]
      ? SchemaExpr<T>
      : NonNullable<T> extends readonly (infer U)[]
        ? SchemaExpr<T> & { readonly [index: number]: DeepExpr<U> }
        : NonNullable<T> extends Record<string, infer V>
          ? SchemaExpr<T> & {
              readonly [K in keyof NonNullable<T>]-?: DeepExpr<NonNullable<T>[K]>;
            } & (string extends keyof NonNullable<T>
                ? { readonly [key: string]: DeepExpr<V> }
                : unknown)
          : SchemaExpr<T>;

export type DeepExpr<T> = DeepExprField<T>;

type RefKeyHelpers<T> =
  T extends Record<string, any>
    ? {
        readonly [
          K in keyof T as NonNullable<T[K]> extends RefPath<any> ? `${K & string}$key` : never
        ]: SchemaExpr<string | null>;
      } & {
        readonly [
          K in keyof T as NonNullable<T[K]> extends RefPath<any> ? `${K & string}__key` : never
        ]: SchemaExpr<string | null>;
      }
    : unknown;

export type EntityExpr<T> = DeepExpr<T> & RefKeyHelpers<T>;

export type EntityDiffGroupExpr = {
  readonly added: DeepExpr<string[]>;
  readonly removed: DeepExpr<string[]>;
  readonly moved: DeepExpr<string[]>;
  readonly modified: DeepExpr<string[]>;
  readonly unchanged: DeepExpr<string[]>;
};

export type DiffExpr = {
  readonly stuttering: DeepExpr<boolean>;
  readonly has_changes: DeepExpr<boolean>;
  readonly hasChanges: DeepExpr<boolean>;
  readonly before_hash: DeepExpr<string>;
  readonly after_hash: DeepExpr<string>;
  readonly [entityType: string]: EntityDiffGroupExpr | DeepExpr<boolean> | DeepExpr<string>;
};

export type EntityMapsExpr = {
  readonly [entityType: string]: DeepExpr<Record<string, any>>;
};

function makeDeepExpr<T>(expr: SchemaExpr<T>): DeepExpr<T> {
  return new Proxy(expr as unknown as Record<string, unknown>, {
    get(target, prop, receiver) {
      if (prop === 'then' || prop === 'toJSON') return undefined;
      if (prop === SchemaExprKind || typeof prop === 'symbol') {
        return Reflect.get(target, prop, receiver);
      }
      if (prop in target) {
        const val = Reflect.get(target, prop, receiver);
        if (typeof val === 'function') {
          return (...args: unknown[]) => {
            const out = (val as (...a: unknown[]) => unknown).apply(target, args);
            if (isPlainObject(out) && SchemaExprKind in out) {
              return makeDeepExpr(out as unknown as SchemaExpr<any>);
            }
            return out;
          };
        }
        return val;
      }
      if (typeof prop === 'string') {
        if (/^\d+$/.test(prop)) {
          return makeDeepExpr((target as unknown as SchemaExpr<any>).at(Number(prop)));
        }
        return makeDeepExpr((target as unknown as SchemaExpr<any>).prop(prop));
      }
      return undefined;
    },
  }) as unknown as DeepExpr<T>;
}

function makeNameExpr<T>(name: string): DeepExpr<T> {
  return makeDeepExpr(new SchemaExpr<T>({ e: 'name', name }));
}

function makeCtxObject<T extends Record<string, unknown>>(obj: T): T {
  return new Proxy(obj, {
    get(target, prop, receiver) {
      if (prop === 'then' || prop === 'toJSON') return undefined;
      return Reflect.get(target, prop, receiver);
    },
  });
}

function makeEntityMapsProxy(rootName: 'before_entities' | 'after_entities'): EntityMapsExpr {
  const base = new SchemaExpr({ e: 'name', name: rootName });
  return new Proxy(
    {},
    {
      get(_target, prop) {
        if (prop === 'then' || prop === 'toJSON' || typeof prop !== 'string') return undefined;
        return makeDeepExpr(base.prop(prop));
      },
    },
  );
}

function makeDiffProxy(): DiffExpr {
  const diffBase = new SchemaExpr({ e: 'name', name: 'diff' });
  return new Proxy(
    {},
    {
      get(_target, prop) {
        if (prop === 'then' || prop === 'toJSON' || typeof prop !== 'string') return undefined;
        const mapped = prop === 'hasChanges' ? 'has_changes' : prop;
        return makeDeepExpr(diffBase.prop(mapped));
      },
    },
  ) as DiffExpr;
}

export type TransitionRuleInput =
  AssertSpec | WhenSpec | (AssertSpec | WhenSpec)[] | ExprLike<boolean>;

function isAssertOrWhenSpec(x: unknown): x is AssertSpec | WhenSpec {
  if (!isPlainObject(x)) return false;
  if ('kind' in x && x.kind === 'assert') return true;
  if ('cond' in x && 'body' in x && Array.isArray(x.body)) return true;
  return false;
}

function ruleInputToIrMembers(input: TransitionRuleInput, defaultName: string): IrMember[] {
  if (Array.isArray(input)) {
    const out: IrMember[] = [];
    for (const item of input) {
      if ('cond' in item && 'body' in item) {
        out.push({
          m: 'when',
          cond: toIrExpr(item.cond),
          body: ruleInputToIrMembers(item.body, defaultName),
        });
      } else {
        out.push({
          m: 'assert',
          name: item.name,
          cond: toIrExpr(item.cond),
          ...(item.tail ? { tail: item.tail } : {}),
        });
      }
    }
    return out;
  }
  if (isAssertOrWhenSpec(input)) {
    return ruleInputToIrMembers([input], defaultName);
  }
  return [{ m: 'assert', name: defaultName, cond: toIrExpr(input) }];
}

export type EntityIdentityBuilderSpec = {
  readonly __kind: 'identity';
  target?: TSchema<any, any, any> | string;
  key: string[];
  scope: 'universe' | 'parent';
  separator?: string;
};

export type EntityInvariantBuilderSpec =
  | {
      readonly __kind: 'entity_invariant_immutable';
      name: string;
      target: TSchema<any, any, any> | string;
      fields: string[];
      severity?: IrSeverity;
      tail?: IrElseTail;
    }
  | {
      readonly __kind: 'entity_invariant_monotonic';
      name: string;
      target: TSchema<any, any, any> | string;
      field: string;
      direction: MonotonicDirection;
      severity?: IrSeverity;
      tail?: IrElseTail;
    }
  | {
      readonly __kind: 'entity_invariant_pred';
      kind: 'on_matched' | 'on_added' | 'on_removed';
      name: string;
      target: TSchema<any, any, any> | string;
      build: (ctx: any) => TransitionRuleInput;
      severity?: IrSeverity;
      tail?: IrElseTail;
    };

export type FrameBuilderSpec<State = any, Event = any> = {
  default: 'preserve_unmentioned' | 'allow_all';
  mutableEntities?: {
    type: TSchema<any, any, any> | string;
    keysExpr?: (ctx: {
      before: DeepExpr<State>;
      event: DeepExpr<Event>;
      before_entities: EntityMapsExpr;
      beforeEntities: EntityMapsExpr;
    }) => ExprLike<string | string[]>;
    fields?: string[];
  }[];
  allowAdd?: (TSchema<any, any, any> | string)[];
  forbidAdd?: (TSchema<any, any, any> | string)[];
  allowRemove?: (TSchema<any, any, any> | string)[];
  forbidRemove?: (TSchema<any, any, any> | string)[];
};

export type FnTransitionBuilderSpec<State = any, NarrowEvent = any> = {
  readonly __kind: 'transition_fn';
  event?: TSchema<any, NarrowEvent, any>;
  tagField?: string;
  tagValue?: string | number | boolean | bigint | null;
  precondition?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    before_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
  }) => TransitionRuleInput;
  preconditions?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    before_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
  }) => TransitionRuleInput;
  compute: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    before_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
  }) => ExprLike<State>;
  frame?: FrameBuilderSpec<State, NarrowEvent>;
  postcondition?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    after: DeepExpr<State>;
    before_entities: EntityMapsExpr;
    after_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
    afterEntities: EntityMapsExpr;
    diff: DiffExpr;
  }) => TransitionRuleInput;
  postconditions?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    after: DeepExpr<State>;
    before_entities: EntityMapsExpr;
    after_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
    afterEntities: EntityMapsExpr;
    diff: DiffExpr;
  }) => TransitionRuleInput;
};

export type RelationTransitionBuilderSpec<State = any, NarrowEvent = any> = {
  readonly __kind: 'transition_relation';
  event?: TSchema<any, NarrowEvent, any>;
  tagField?: string;
  tagValue?: string | number | boolean | bigint | null;
  precondition?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    before_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
  }) => TransitionRuleInput;
  preconditions?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    before_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
  }) => TransitionRuleInput;
  frame?: FrameBuilderSpec<State, NarrowEvent>;
  postcondition?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    after: DeepExpr<State>;
    before_entities: EntityMapsExpr;
    after_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
    afterEntities: EntityMapsExpr;
    diff: DiffExpr;
  }) => TransitionRuleInput;
  postconditions?: (ctx: {
    before: DeepExpr<State>;
    event: DeepExpr<NarrowEvent>;
    after: DeepExpr<State>;
    before_entities: EntityMapsExpr;
    after_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
    afterEntities: EntityMapsExpr;
    diff: DiffExpr;
  }) => TransitionRuleInput;
};

export type DefineTransitionSpec<
  StateSchema extends TSchema<any, any, any>,
  EventSchema extends TSchema<any, any, any> = TSchema<any, any, any>,
> = {
  name?: string;
  state: StateSchema;
  event?: EventSchema;
  types?: Record<string, TSchema<any, any, any>>;
  diagnostics?: DiagnosticDef<any>[];
  dimensions?: { name: string; terms?: { name: string; exp: number }[]; exported?: boolean }[];
  units?: {
    name: string;
    dim?: string;
    factor?: ExprLike<number>;
    base?: string;
    exported?: boolean;
  }[];
  consts?: Record<
    string,
    { type?: TSchema<any, any, any>; expr: ExprLike<any>; exported?: boolean }
  >;
  identities?: Record<string, EntityIdentityBuilderSpec> | EntityIdentityBuilderSpec[];
  entityInvariants?: EntityInvariantBuilderSpec[];
  stateInvariants?: ((ctx: {
    before: DeepExpr<StateSchema extends TSchema<any, infer Out, any> ? Out : any>;
    after: DeepExpr<StateSchema extends TSchema<any, infer Out, any> ? Out : any>;
    before_entities: EntityMapsExpr;
    after_entities: EntityMapsExpr;
    beforeEntities: EntityMapsExpr;
    afterEntities: EntityMapsExpr;
    diff: DiffExpr;
  }) => TransitionRuleInput)[];
  transitions?: Record<
    string,
    FnTransitionBuilderSpec<any, any> | RelationTransitionBuilderSpec<any, any>
  >;
  moduleId?: string;
};

let autoRuleSeq = 0;

function irTypeContainsRef(
  ty: IrType,
  types: Map<string, IrType>,
  seen = new Set<string>(),
): boolean {
  switch (ty.k) {
    case 'prim':
    case 'lit':
    case 'range':
    case 'pattern':
      return false;
    case 'array':
      return irTypeContainsRef(ty.elem, types, seen);
    case 'map':
      return irTypeContainsRef(ty.key, types, seen) || irTypeContainsRef(ty.val, types, seen);
    case 'union':
    case 'isect':
      return ty.arms.some((a) => irTypeContainsRef(a, types, seen));
    case 'func':
      return (
        ty.params.some((p) => irTypeContainsRef(p, types, seen)) ||
        irTypeContainsRef(ty.ret, types, seen)
      );
    case 'record':
      return ty.members.some((m) => {
        if ('type' in m && m.type && irTypeContainsRef(m.type, types, seen)) return true;
        if (m.m === 'when')
          return m.body.some(
            (sub) => 'type' in sub && sub.type && irTypeContainsRef(sub.type, types, seen),
          );
        return false;
      });
    case 'named': {
      if (ty.name === 'ref') return true;
      if (ty.name === 'quantity' || seen.has(ty.name)) return false;
      const t = types.get(ty.name);
      if (!t) return false;
      const ns = new Set(seen);
      ns.add(ty.name);
      return irTypeContainsRef(t, types, ns);
    }
  }
}

function irMembersToCondExpr(members: IrMember[]): { cond: IrExpr; tail?: IrElseTail } {
  const parts: { cond: IrExpr; tail?: IrElseTail }[] = [];
  for (const m of members) {
    if (m.m === 'assert') {
      parts.push({ cond: m.cond, ...(m.tail ? { tail: m.tail } : {}) });
    } else if (m.m === 'when') {
      const inner = irMembersToCondExpr(m.body);
      parts.push({
        cond: {
          e: 'bin',
          op: '||',
          l: { e: 'un', op: '!', x: m.cond },
          r: inner.cond,
        },
        ...(inner.tail ? { tail: inner.tail } : {}),
      });
    }
  }
  if (parts.length === 0) return { cond: { e: 'lit', value: { k: 'bool', v: true } } };
  if (parts.length === 1) return parts[0];
  return {
    cond: parts
      .slice(1)
      .reduce<IrExpr>((acc, cur) => ({ e: 'bin', op: '&&', l: acc, r: cur.cond }), parts[0].cond),
  };
}

function resolveSchemaTargetName(
  target: TSchema<any, any, any> | string,
  schemasByName: Map<string, TSchema<any, any, any>>,
  explicitTypes?: Record<string, TSchema<any, any, any>>,
): string {
  if (typeof target === 'string') return target;
  if (target.meta.name) return target.meta.name;
  for (const [n, s] of schemasByName) if (s === target) return n;
  if (explicitTypes) {
    for (const [n, s] of Object.entries(explicitTypes)) if (s === target) return n;
  }
  throw new TransitionError([
    makeIssue(
      'compile',
      'error',
      'entity target schema must be named via .named(...) or registered in types',
      '$.identities',
      '$',
      { code: 'E4001' },
    ),
  ]);
}

function toIrScalar(v: string | number | boolean | bigint | null): IrScalar {
  if (v === null) return { k: 'null' };
  if (typeof v === 'boolean') return { k: 'bool', v };
  if (typeof v === 'bigint') return { k: 'int', v: v.toString() };
  if (typeof v === 'string') return { k: 'string', v };
  if (Number.isInteger(v)) return { k: 'int', v: String(v) };
  return { k: 'float', v: canonicalFloat(v) };
}

export const Transition = {
  identity(
    targetOrOpts:
      | TSchema<any, any, any>
      | string
      | { key: string | string[]; scope?: 'universe' | 'parent'; separator?: string },
    maybeKeyOrOpts?: string | string[] | { scope?: 'universe' | 'parent'; separator?: string },
    maybeOpts?: { scope?: 'universe' | 'parent'; separator?: string },
  ): EntityIdentityBuilderSpec {
    if (isPlainObject(targetOrOpts) && !(SchemaKind in targetOrOpts)) {
      const k = targetOrOpts.key;
      return {
        __kind: 'identity',
        key: Array.isArray(k) ? [...k] : [k],
        scope: targetOrOpts.scope ?? 'universe',
        ...(targetOrOpts.separator !== undefined ? { separator: targetOrOpts.separator } : {}),
      };
    }
    const keyRaw =
      typeof maybeKeyOrOpts === 'string' || Array.isArray(maybeKeyOrOpts) ? maybeKeyOrOpts : ['id'];
    const opts =
      isPlainObject(maybeKeyOrOpts) && !Array.isArray(maybeKeyOrOpts) ? maybeKeyOrOpts : maybeOpts;
    return {
      __kind: 'identity',
      target: targetOrOpts,
      key: Array.isArray(keyRaw) ? [...keyRaw] : [keyRaw],
      scope: opts?.scope ?? 'universe',
      ...(opts?.separator !== undefined ? { separator: opts.separator } : {}),
    };
  },

  immutable(
    target: TSchema<any, any, any> | string,
    fields: string[],
    opts?: { name?: string; severity?: IrSeverity; tail?: IrElseTail },
  ): EntityInvariantBuilderSpec {
    return {
      __kind: 'entity_invariant_immutable',
      name: opts?.name ?? `immutable_${++autoRuleSeq}`,
      target,
      fields: [...fields],
      ...(opts?.severity !== undefined ? { severity: opts.severity } : {}),
      ...(opts?.tail !== undefined ? { tail: opts.tail } : {}),
    };
  },

  monotonic(
    target: TSchema<any, any, any> | string,
    field: string,
    direction: MonotonicDirection = 'non_decreasing',
    opts?: { name?: string; severity?: IrSeverity; tail?: IrElseTail },
  ): EntityInvariantBuilderSpec {
    return {
      __kind: 'entity_invariant_monotonic',
      name: opts?.name ?? `monotonic_${++autoRuleSeq}`,
      target,
      field,
      direction,
      ...(opts?.severity !== undefined ? { severity: opts.severity } : {}),
      ...(opts?.tail !== undefined ? { tail: opts.tail } : {}),
    };
  },

  onMatched<T extends TSchema<any, any, any>, State = any>(
    target: T | string,
    build: (ctx: {
      before: DeepExpr<State>;
      after: DeepExpr<State>;
      beforeEntity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      afterEntity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      before_entity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      after_entity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      entityKey: DeepExpr<string>;
      entity_key: DeepExpr<string>;
      moved: DeepExpr<boolean>;
      modifiedFields: DeepExpr<string[]>;
      modified_fields: DeepExpr<string[]>;
      beforeEntities: EntityMapsExpr;
      afterEntities: EntityMapsExpr;
      before_entities: EntityMapsExpr;
      after_entities: EntityMapsExpr;
      diff: DiffExpr;
    }) => TransitionRuleInput,
    opts?: { name?: string; severity?: IrSeverity; tail?: IrElseTail },
  ): EntityInvariantBuilderSpec {
    return {
      __kind: 'entity_invariant_pred',
      kind: 'on_matched',
      name: opts?.name ?? `on_matched_${++autoRuleSeq}`,
      target,
      build,
      ...(opts?.severity !== undefined ? { severity: opts.severity } : {}),
      ...(opts?.tail !== undefined ? { tail: opts.tail } : {}),
    };
  },

  onAdded<T extends TSchema<any, any, any>, State = any>(
    target: T | string,
    build: (ctx: {
      after: DeepExpr<State>;
      afterEntity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      after_entity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      entityKey: DeepExpr<string>;
      entity_key: DeepExpr<string>;
      afterEntities: EntityMapsExpr;
      after_entities: EntityMapsExpr;
    }) => TransitionRuleInput,
    opts?: { name?: string; severity?: IrSeverity; tail?: IrElseTail },
  ): EntityInvariantBuilderSpec {
    return {
      __kind: 'entity_invariant_pred',
      kind: 'on_added',
      name: opts?.name ?? `on_added_${++autoRuleSeq}`,
      target,
      build,
      ...(opts?.severity !== undefined ? { severity: opts.severity } : {}),
      ...(opts?.tail !== undefined ? { tail: opts.tail } : {}),
    };
  },

  onRemoved<T extends TSchema<any, any, any>, State = any>(
    target: T | string,
    build: (ctx: {
      before: DeepExpr<State>;
      beforeEntity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      before_entity: EntityExpr<T extends TSchema<any, infer Out, any> ? Out : any>;
      entityKey: DeepExpr<string>;
      entity_key: DeepExpr<string>;
      beforeEntities: EntityMapsExpr;
      before_entities: EntityMapsExpr;
    }) => TransitionRuleInput,
    opts?: { name?: string; severity?: IrSeverity; tail?: IrElseTail },
  ): EntityInvariantBuilderSpec {
    return {
      __kind: 'entity_invariant_pred',
      kind: 'on_removed',
      name: opts?.name ?? `on_removed_${++autoRuleSeq}`,
      target,
      build,
      ...(opts?.severity !== undefined ? { severity: opts.severity } : {}),
      ...(opts?.tail !== undefined ? { tail: opts.tail } : {}),
    };
  },

  fn<State = any, NarrowEvent = any>(
    spec: Omit<FnTransitionBuilderSpec<State, NarrowEvent>, '__kind'>,
  ): FnTransitionBuilderSpec<State, NarrowEvent> {
    return { __kind: 'transition_fn', ...spec };
  },

  relation<State = any, NarrowEvent = any>(
    spec: Omit<RelationTransitionBuilderSpec<State, NarrowEvent>, '__kind'>,
  ): RelationTransitionBuilderSpec<State, NarrowEvent> {
    return { __kind: 'transition_relation', ...spec };
  },

  assert: Assert,

  define<
    StateSchema extends TSchema<any, any, any>,
    EventSchema extends TSchema<any, any, any> = TSchema<any, any, any>,
  >(
    spec: DefineTransitionSpec<StateSchema, EventSchema>,
  ): CompiledTransition<
    StateSchema extends TSchema<any, infer Out, any> ? Out : any,
    EventSchema extends TSchema<any, infer EvOut, any> ? EvOut : any
  > {
    const stateBuild = buildSchemaIrEnvelope({
      root: spec.state,
      ...(spec.types ? { types: spec.types } : {}),
      ...(spec.diagnostics ? { diagnostics: spec.diagnostics } : {}),
      ...(spec.dimensions ? { dimensions: spec.dimensions } : {}),
      ...(spec.units ? { units: spec.units } : {}),
      ...(spec.consts ? { consts: spec.consts } : {}),
      moduleId: spec.moduleId ?? 'main',
    });

    // Determine state_type & ensure it's named in state_model.
    let stateTypeName = spec.state.meta.name;
    const stateMod = stateBuild.envelope.modules.find((m) => m.id === stateBuild.envelope.entry)!;
    if (!stateTypeName) {
      for (const [name, s] of stateBuild.schemasByName) {
        if (s === spec.state) {
          stateTypeName = name;
          break;
        }
      }
    }
    if (!stateTypeName) {
      stateTypeName = stateBuild.anonRootName ?? '__State';
      const valInput = stateMod.declarations.find((d) => d.d === 'input' && d.name === '__value');
      const rootTy = valInput && valInput.d === 'input' ? valInput.type : spec.state.ir;
      stateMod.declarations = stateMod.declarations.filter(
        (d) => !(d.d === 'input' && d.name === '__value'),
      );
      stateMod.declarations.push({ d: 'type', name: stateTypeName, type: rootTy });
      stateMod.declarations.push({
        d: 'input',
        name: 'state',
        type: { k: 'named', name: stateTypeName, args: [] },
      });
    } else {
      stateMod.declarations = stateMod.declarations.map((d) =>
        d.d === 'input' && d.name === '__value' ? { ...d, name: 'state' } : d,
      );
    }

    const eventBuild = spec.event
      ? buildSchemaIrEnvelope({
          root: spec.event,
          ...(spec.types ? { types: spec.types } : {}),
          ...(spec.diagnostics ? { diagnostics: spec.diagnostics } : {}),
          ...(spec.dimensions ? { dimensions: spec.dimensions } : {}),
          ...(spec.units ? { units: spec.units } : {}),
          ...(spec.consts ? { consts: spec.consts } : {}),
          moduleId: 'event',
        })
      : undefined;

    const extractArmIrType = (s: TSchema<any, any, any>): IrType => {
      if (s.meta.name && stateBuild.schemasByName.has(s.meta.name)) {
        return { k: 'named', name: s.meta.name, args: [] };
      }
      if (eventBuild && s.meta.name && eventBuild.schemasByName.has(s.meta.name)) {
        return { k: 'named', name: s.meta.name, args: [] };
      }
      const armEnv = buildSchemaIrEnvelope({
        root: s,
        ...(spec.types ? { types: spec.types } : {}),
        ...(spec.diagnostics ? { diagnostics: spec.diagnostics } : {}),
        ...(spec.dimensions ? { dimensions: spec.dimensions } : {}),
        ...(spec.units ? { units: spec.units } : {}),
        ...(spec.consts ? { consts: spec.consts } : {}),
      });
      const mod = armEnv.envelope.modules.find((m) => m.id === armEnv.envelope.entry);
      const inp = mod?.declarations.find((d) => d.d === 'input' && d.name === '__value');
      if (inp && inp.d === 'input') return inp.type;
      return s.ir;
    };

    const identities: IrEntityIdentity[] = [];
    if (Array.isArray(spec.identities)) {
      for (const idSpec of spec.identities) {
        if (!idSpec.target) {
          throw new TransitionError([
            makeIssue(
              'compile',
              'error',
              'array form Transition.identity requires target schema',
              '$.identities',
              '$',
              {
                code: 'E4001',
              },
            ),
          ]);
        }
        identities.push({
          type: resolveSchemaTargetName(idSpec.target, stateBuild.schemasByName, spec.types),
          key: [...idSpec.key],
          scope: idSpec.scope,
          ...(idSpec.separator !== undefined ? { separator: idSpec.separator } : {}),
        });
      }
    } else if (spec.identities) {
      for (const [typeName, idSpec] of Object.entries(spec.identities)) {
        identities.push({
          type: idSpec.target
            ? resolveSchemaTargetName(idSpec.target, stateBuild.schemasByName, spec.types)
            : typeName,
          key: [...idSpec.key],
          scope: idSpec.scope,
          ...(idSpec.separator !== undefined ? { separator: idSpec.separator } : {}),
        });
      }
    }

    const beforeEntitiesProxy = makeEntityMapsProxy('before_entities');
    const afterEntitiesProxy = makeEntityMapsProxy('after_entities');
    const diffProxy = makeDiffProxy();

    const entityInvariants: IrEntityInvariant[] = (spec.entityInvariants ?? []).map((ei) => {
      const tName = resolveSchemaTargetName(ei.target, stateBuild.schemasByName, spec.types);
      if (ei.__kind === 'entity_invariant_immutable') {
        return {
          kind: 'immutable',
          name: ei.name,
          type: tName,
          fields: [...ei.fields],
          ...(ei.severity !== undefined ? { severity: ei.severity } : {}),
          ...(ei.tail !== undefined ? { tail: ei.tail } : {}),
        };
      }
      if (ei.__kind === 'entity_invariant_monotonic') {
        return {
          kind: 'monotonic',
          name: ei.name,
          type: tName,
          field: ei.field,
          direction: ei.direction,
          ...(ei.severity !== undefined ? { severity: ei.severity } : {}),
          ...(ei.tail !== undefined ? { tail: ei.tail } : {}),
        };
      }
      const ctx = makeCtxObject({
        before: makeNameExpr('before'),
        after: makeNameExpr('after'),
        beforeEntity: makeNameExpr('before_entity'),
        afterEntity: makeNameExpr('after_entity'),
        before_entity: makeNameExpr('before_entity'),
        after_entity: makeNameExpr('after_entity'),
        entityKey: makeNameExpr('entity_key'),
        entity_key: makeNameExpr('entity_key'),
        moved: makeNameExpr('moved'),
        modifiedFields: makeNameExpr('modified_fields'),
        modified_fields: makeNameExpr('modified_fields'),
        beforeEntities: beforeEntitiesProxy,
        afterEntities: afterEntitiesProxy,
        before_entities: beforeEntitiesProxy,
        after_entities: afterEntitiesProxy,
        diff: diffProxy,
      });
      const built = ei.build(ctx);
      const members = ruleInputToIrMembers(built, ei.name);
      const { cond, tail } = irMembersToCondExpr(members);
      return {
        kind: ei.kind,
        name: ei.name,
        type: tName,
        cond,
        ...(ei.severity !== undefined ? { severity: ei.severity } : {}),
        ...(tail ? { tail } : ei.tail ? { tail: ei.tail } : {}),
      };
    });

    const convertFrame = (fr: FrameBuilderSpec): IrFramePolicy => ({
      default: fr.default,
      ...(fr.mutableEntities !== undefined
        ? {
            mutable_entities: fr.mutableEntities.map((mr) => ({
              type: resolveSchemaTargetName(mr.type, stateBuild.schemasByName, spec.types),
              ...(mr.keysExpr
                ? {
                    keys_expr: toIrExpr(
                      mr.keysExpr(
                        makeCtxObject({
                          before: makeNameExpr('before'),
                          event: makeNameExpr('event'),
                          before_entities: beforeEntitiesProxy,
                          beforeEntities: beforeEntitiesProxy,
                        }),
                      ),
                    ),
                  }
                : {}),
              ...(mr.fields ? { fields: [...mr.fields] } : {}),
            })),
          }
        : {}),
      ...(fr.allowAdd !== undefined
        ? {
            allow_add: fr.allowAdd.map((x) =>
              resolveSchemaTargetName(x, stateBuild.schemasByName, spec.types),
            ),
          }
        : {}),
      ...(fr.forbidAdd !== undefined
        ? {
            forbid_add: fr.forbidAdd.map((x) =>
              resolveSchemaTargetName(x, stateBuild.schemasByName, spec.types),
            ),
          }
        : {}),
      ...(fr.allowRemove !== undefined
        ? {
            allow_remove: fr.allowRemove.map((x) =>
              resolveSchemaTargetName(x, stateBuild.schemasByName, spec.types),
            ),
          }
        : {}),
      ...(fr.forbidRemove !== undefined
        ? {
            forbid_remove: fr.forbidRemove.map((x) =>
              resolveSchemaTargetName(x, stateBuild.schemasByName, spec.types),
            ),
          }
        : {}),
    });

    const transitions: IrTransitionDef[] = [];
    for (const [trName, trSpec] of Object.entries(spec.transitions ?? {})) {
      const preCtx = makeCtxObject({
        before: makeNameExpr<any>('before'),
        event: makeNameExpr<any>('event'),
        before_entities: beforeEntitiesProxy,
        beforeEntities: beforeEntitiesProxy,
      });
      const postCtx = makeCtxObject({
        before: makeNameExpr<any>('before'),
        event: makeNameExpr<any>('event'),
        after: makeNameExpr<any>('after'),
        before_entities: beforeEntitiesProxy,
        after_entities: afterEntitiesProxy,
        beforeEntities: beforeEntitiesProxy,
        afterEntities: afterEntitiesProxy,
        diff: diffProxy,
      });
      const preBuilder = trSpec.preconditions ?? trSpec.precondition;
      const postBuilder = trSpec.postconditions ?? trSpec.postcondition;
      const preconditions = preBuilder
        ? ruleInputToIrMembers(preBuilder(preCtx), `${trName}_precondition`)
        : [];
      const postconditions = postBuilder
        ? ruleInputToIrMembers(postBuilder(postCtx), `${trName}_postcondition`)
        : [];
      const eventType = trSpec.event ? extractArmIrType(trSpec.event) : undefined;
      const frame = trSpec.frame ? convertFrame(trSpec.frame) : undefined;

      transitions.push({
        name: trName,
        kind: trSpec.__kind === 'transition_fn' ? 'function' : 'relation',
        ...(trSpec.tagField !== undefined ? { tag_field: trSpec.tagField } : {}),
        ...(trSpec.tagValue !== undefined ? { tag_value: toIrScalar(trSpec.tagValue) } : {}),
        ...(eventType !== undefined ? { event_type: eventType } : {}),
        preconditions,
        ...(trSpec.__kind === 'transition_fn' ? { compute: toIrExpr(trSpec.compute(preCtx)) } : {}),
        ...(frame !== undefined ? { frame } : {}),
        postconditions,
      });
    }

    type StateOut = StateSchema extends TSchema<any, infer Out, any> ? Out : any;
    const stateInvariants: IrMember[] = [];
    for (let i = 0; i < (spec.stateInvariants?.length ?? 0); i++) {
      const buildFn = spec.stateInvariants![i];
      const ctx = makeCtxObject({
        before: makeNameExpr<StateOut>('before'),
        after: makeNameExpr<StateOut>('after'),
        before_entities: beforeEntitiesProxy,
        after_entities: afterEntitiesProxy,
        beforeEntities: beforeEntitiesProxy,
        afterEntities: afterEntitiesProxy,
        diff: diffProxy,
      });
      stateInvariants.push(...ruleInputToIrMembers(buildFn(ctx), `state_invariant_${i}`));
    }

    const diagDecls: IrDecl[] = (spec.diagnostics ?? []).map((d) => ({
      d: 'diagnostic',
      name: d.diagName,
      params: d.params.map((p: { name: string; type: TSchema<any, any, any> }) => ({
        name: p.name,
        type: p.type.meta.name ? { k: 'named', name: p.type.meta.name, args: [] } : p.type.ir,
      })),
      severity: d.severity,
      template: d.template,
      exported: true,
    }));

    const env: TransitionIrEnvelope = {
      transition_ir_version: TRANSITION_IR_VERSION,
      name: spec.name ?? stateTypeName,
      state_model: stateBuild.envelope,
      state_type: stateTypeName,
      ...(eventBuild ? { event_model: eventBuild.envelope } : {}),
      identities,
      entity_invariants: entityInvariants,
      state_invariants: stateInvariants,
      transitions,
      diagnostics: diagDecls,
      extensions: [],
    };

    const stateBigIntPaths = collectBigIntPaths(spec.state, stateBuild.schemasByName);
    const eventBigIntPaths = spec.event
      ? collectBigIntPaths(spec.event, eventBuild?.schemasByName ?? new Map())
      : new Set<string>();
    return compileTransition(env, { stateBigIntPaths, eventBigIntPaths, strictJsSafeInt: true });
  },
};
