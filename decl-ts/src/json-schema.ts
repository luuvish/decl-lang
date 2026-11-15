/**
 * Loss-aware bidirectional JSON Schema Draft 2020-12 converter (`toJsonSchema`,
 * `fromJsonSchema`, `exportHybridBundle`) backed cleanly by `decl-ir/v1` and `CompiledModel`.
 *
 * Imports zero parser or WASM modules (`parse.ts` is never imported).
 */
import {
  canonicalFloat,
  IR_VERSION,
  validateIrEnvelope,
  type IrAnnotation,
  type IrBound,
  type IrDecl,
  type IrElseTail,
  type IrEnvelope,
  type IrExpr,
  type IrMember,
  type IrModule,
  type IrScalar,
  type IrType,
} from './ir.ts';
import { compileModel, CompiledModel, type CoreDiagnostic } from './core-model.ts';
import { CompiledSchema, SchemaKind, TypeCompiler, type TSchema } from './schema.ts';
import { keyOfVec, patternError, type Env } from './semantics.ts';

export type LossPolicy = 'report' | 'strict' | 'embed';
export type Fidelity = 'exact' | 'narrowed';

export type SchemaLossKind =
  | 'semantic_constraint'
  | 'derived_computation'
  | 'hidden_member'
  | 'reference_target'
  | 'unit_quantity'
  | 'computed_default'
  | 'reverse_query'
  | 'int64_precision'
  | 'non_portable_regex'
  | 'unsupported_combinator';

export type SchemaLossBoundary = 'input' | 'output' | 'both';
export type SchemaLossImpact = 'runtime_only' | 'lossy_roundtrip' | 'rejected';

export type SchemaLoss = {
  kind: SchemaLossKind;
  path: string;
  construct: string;
  boundary: SchemaLossBoundary;
  impact: SchemaLossImpact;
  detail: string;
};

export class SchemaLossError extends Error {
  readonly losses: SchemaLoss[];

  constructor(losses: SchemaLoss[], message?: string) {
    super(
      message ??
        `schema conversion encountered ${losses.length} semantic loss(es): ${losses
          .map((l) => `${l.kind}@${l.path}`)
          .join(', ')}`,
    );
    this.name = 'SchemaLossError';
    this.losses = losses;
  }
}

export type ToJsonSchemaOptions = {
  target?: 'draft-2020-12';
  boundary?: 'input' | 'output';
  lossPolicy?: LossPolicy;
  bigintJson?: 'number' | 'string-pattern';
  title?: string;
  rootType?: string;
};

export type JsonSchemaResult = {
  schema: Record<string, unknown>;
  losses: SchemaLoss[];
  fidelity: Fidelity;
};

export type FromJsonSchemaOptions = {
  lossPolicy?: LossPolicy;
  rootType?: string;
  moduleId?: string;
};

export type FromJsonSchemaResult = {
  model: CompiledModel;
  losses: SchemaLoss[];
  fidelity: Fidelity;
};

export type HybridBundle = {
  ir: IrEnvelope;
  jsonSchema: Record<string, unknown>;
  losses: SchemaLoss[];
  fidelity: Fidelity;
};

export const DRAFT_2020_12_SCHEMA_URI = 'https://json-schema.org/draft/2020-12/schema';

const CANONICAL_REF_PATTERN =
  '^\\$(?:\\.[A-Za-z_][A-Za-z0-9_]*|\\[[0-9]+\\]|\\["(?:[^"\\\\]|\\\\.)*"\\])*$';
const INT_STRING_PATTERN = '^-?(?:0|[1-9][0-9]*)$';
const UINT_STRING_PATTERN = '^(?:0|[1-9][0-9]*)$';

function cmpLex(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function sortLosses(losses: SchemaLoss[]): SchemaLoss[] {
  const seen = new Set<string>();
  const out: SchemaLoss[] = [];
  for (const l of losses) {
    const key = `${l.path}\0${l.kind}\0${l.construct}\0${l.boundary}\0${l.detail}`;
    if (!seen.has(key)) {
      seen.add(key);
      out.push(l);
    }
  }
  out.sort(
    (a, b) =>
      cmpLex(a.path, b.path) ||
      cmpLex(a.kind, b.kind) ||
      cmpLex(a.construct, b.construct) ||
      cmpLex(a.boundary, b.boundary) ||
      cmpLex(a.detail, b.detail),
  );
  return out;
}

// ---------------- IR helpers & origin normalization ----------------

export function normalizeEnvelope(env: IrEnvelope): IrEnvelope {
  const stripOrigin = (obj: unknown): unknown => {
    if (Array.isArray(obj)) return obj.map(stripOrigin);
    if (obj && typeof obj === 'object') {
      const rec = obj as Record<string, unknown>;
      const out: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(rec)) {
        if (k === 'origin' || v === undefined) continue;
        out[k] = stripOrigin(v);
      }
      return out;
    }
    return obj;
  };
  return stripOrigin(env) as IrEnvelope;
}

function scalarToJsValue(
  scalar: IrScalar,
): { ok: true; value: unknown } | { ok: false; detail: string } {
  switch (scalar.k) {
    case 'null':
      return { ok: true, value: null };
    case 'bool':
      return { ok: true, value: scalar.v };
    case 'string':
      return { ok: true, value: scalar.v };
    case 'float':
      return { ok: true, value: Number(scalar.v) };
    case 'int': {
      const b = BigInt(scalar.v);
      if (b > BigInt(Number.MAX_SAFE_INTEGER) || b < BigInt(Number.MIN_SAFE_INTEGER)) {
        return { ok: false, detail: `integer ${scalar.v} exceeds IEEE-754 safe integer range` };
      }
      return { ok: true, value: Number(b) };
    }
  }
}

function resolveIntBound(bound: IrBound, env: Env): bigint | undefined {
  if (bound.k === 'int') return BigInt(bound.v);
  if (bound.k === 'const') {
    const val = env.constNum(bound.name);
    if (typeof val === 'bigint') return val;
    if (typeof val === 'number' && Number.isInteger(val)) return BigInt(val);
  }
  return undefined;
}

function resolveFloatBound(bound: IrBound, env: Env): number | undefined {
  if (bound.k === 'float') return Number(bound.v);
  if (bound.k === 'int') return Number(BigInt(bound.v));
  if (bound.k === 'const') {
    const val = env.constNum(bound.name);
    if (typeof val === 'number') return val;
    if (typeof val === 'bigint') return Number(val);
  }
  return undefined;
}

function isSafeInt(b: bigint): boolean {
  return b >= BigInt(Number.MIN_SAFE_INTEGER) && b <= BigInt(Number.MAX_SAFE_INTEGER);
}

function isStdMember(expr: IrExpr, ns: string, fn: string): boolean {
  return (
    expr.e === 'member' &&
    expr.name === fn &&
    expr.x.e === 'member' &&
    expr.x.name === ns &&
    expr.x.x.e === 'name' &&
    expr.x.x.name === 'std'
  );
}

function matchIntPred(pred: IrExpr): { op: '>=' | '<='; value: bigint } | undefined {
  if (pred.e !== 'call' || pred.args.length !== 1) return undefined;
  const arg = pred.args[0];
  if (arg.e !== 'lit' || arg.value.k !== 'int') return undefined;
  if (isStdMember(pred.fn, 'int', 'at_least')) {
    return { op: '>=', value: BigInt(arg.value.v) };
  }
  if (isStdMember(pred.fn, 'int', 'at_most')) {
    return { op: '<=', value: BigInt(arg.value.v) };
  }
  return undefined;
}

function matchStringLengthPred(pred: IrExpr): { op: '>=' | '<='; value: number } | undefined {
  if (pred.e !== 'lambda' || pred.params.length !== 1) return undefined;
  const p = pred.params[0];
  const body = pred.body;
  if (body.e !== 'bin' || (body.op !== '>=' && body.op !== '<=')) return undefined;
  if (
    body.l.e === 'call' &&
    isStdMember(body.l.fn, 'string', 'length') &&
    body.l.args.length === 1 &&
    body.l.args[0].e === 'name' &&
    body.l.args[0].name === p &&
    body.r.e === 'lit' &&
    body.r.value.k === 'int'
  ) {
    const b = BigInt(body.r.value.v);
    if (b >= 0n && isSafeInt(b)) {
      return { op: body.op, value: Number(b) };
    }
  }
  return undefined;
}

function matchFloatPred(pred: IrExpr): { op: '>=' | '<=' | '<' | '>'; value: number } | undefined {
  if (pred.e !== 'lambda' || pred.params.length !== 1) return undefined;
  const p = pred.params[0];
  const body = pred.body;
  if (body.e !== 'bin') return undefined;
  if (body.op !== '>=' && body.op !== '<=' && body.op !== '<' && body.op !== '>') return undefined;
  if (
    body.l.e === 'name' &&
    body.l.name === p &&
    body.r.e === 'lit' &&
    (body.r.value.k === 'float' || body.r.value.k === 'int')
  ) {
    return { op: body.op, value: Number(body.r.value.v) };
  }
  return undefined;
}

function exprHasReferrers(expr: IrExpr): boolean {
  switch (expr.e) {
    case 'referrers':
      return true;
    case 'lit':
    case 'quantity':
    case 'name':
    case 'ctx':
    case 'pattern':
      return false;
    case 'template':
      return expr.parts.some((p) => p.k === 'expr' && exprHasReferrers(p.expr));
    case 'obj':
      return expr.entries.some((e) => exprHasReferrers(e.kind === 'spread' ? e.expr : e.val));
    case 'arr':
      return expr.items.some((i) => exprHasReferrers(i.expr));
    case 'comp':
      return (
        exprHasReferrers(expr.head) ||
        expr.clauses.some((c) => exprHasReferrers(c.iter) || c.filters.some(exprHasReferrers))
      );
    case 'mapcomp':
      return (
        exprHasReferrers(expr.key) ||
        exprHasReferrers(expr.val) ||
        expr.clauses.some((c) => exprHasReferrers(c.iter) || c.filters.some(exprHasReferrers))
      );
    case 'bin':
      return exprHasReferrers(expr.l) || exprHasReferrers(expr.r);
    case 'un':
      return exprHasReferrers(expr.x);
    case 'if':
      return exprHasReferrers(expr.c) || exprHasReferrers(expr.t) || exprHasReferrers(expr.f);
    case 'lambda':
      return exprHasReferrers(expr.body);
    case 'call':
      return exprHasReferrers(expr.fn) || expr.args.some(exprHasReferrers);
    case 'member':
      return exprHasReferrers(expr.x);
    case 'index':
      return exprHasReferrers(expr.x) || exprHasReferrers(expr.i);
    case 'with':
      return exprHasReferrers(expr.base) || exprHasReferrers(expr.patch);
    case 'match':
      return exprHasReferrers(expr.subject) || expr.arms.some((a) => exprHasReferrers(a.body));
  }
}

function annotationsMeta(annotations: IrAnnotation[] | undefined): {
  description?: string;
  deprecated?: boolean;
} {
  if (!annotations) return {};
  const out: { description?: string; deprecated?: boolean } = {};
  for (const ann of annotations) {
    if (ann.name === 'doc' && ann.args.length === 1) {
      const a = ann.args[0];
      if (a.e === 'lit' && a.value.k === 'string') out.description = a.value.v;
    } else if (ann.name === 'deprecated') {
      out.deprecated = true;
    }
  }
  return out;
}

function extractUnitEnumForDimension(dimType: IrType, env: Env): string[] | undefined {
  if (dimType.k !== 'named') return undefined;
  let targetDimKey: string;
  try {
    targetDimKey = keyOfVec(env.resolveDim(dimType.name));
  } catch {
    return undefined;
  }
  const units: string[] = [];
  for (const unitName of env.unitDecls.keys()) {
    try {
      const info = env.unitInfo(unitName);
      if (info.key === targetDimKey) units.push(unitName);
    } catch {
      // ignore unresolved units
    }
  }
  if (units.length === 0) return undefined;
  units.sort(cmpLex);
  return units;
}

// ---------------- Export: Decl -> JSON Schema Draft 2020-12 ----------------

type ExportContext = {
  env: Env;
  envelope: IrEnvelope;
  entryMod: IrModule;
  boundary: 'input' | 'output';
  lossPolicy: LossPolicy;
  bigintJson: 'number' | 'string-pattern';
  embed: boolean;
  typeDeclsByName: Map<string, Extract<IrDecl, { d: 'type' }>>;
  funcDeclsByName: Map<string, Extract<IrDecl, { d: 'func' }>>;
  constDeclsByName: Map<string, Extract<IrDecl, { d: 'const' }>>;
  losses: SchemaLoss[];
  anonRootName: string | undefined;
};

function inferExprJsonSchema(
  expr: IrExpr,
  ec: ExportContext,
  memberSchemas: Map<string, Record<string, unknown>>,
): Record<string, unknown> {
  switch (expr.e) {
    case 'lit': {
      switch (expr.value.k) {
        case 'null':
          return { type: 'null' };
        case 'bool':
          return { type: 'boolean' };
        case 'string':
          return { type: 'string' };
        case 'int':
          return ec.bigintJson === 'string-pattern'
            ? { type: 'string', pattern: INT_STRING_PATTERN }
            : { type: 'integer' };
        case 'float':
          return { type: 'number' };
      }
      break;
    }
    case 'template':
      return { type: 'string' };
    case 'quantity':
      return {
        type: 'object',
        properties: { value: { type: 'number' }, unit: { type: 'string' } },
        required: ['value', 'unit'],
        additionalProperties: false,
      };
    case 'arr':
    case 'comp':
    case 'referrers':
      return { type: 'array' };
    case 'obj':
    case 'mapcomp':
      return { type: 'object' };
    case 'pattern':
      return { type: 'string' };
    case 'name': {
      if (memberSchemas.has(expr.name)) {
        return { ...memberSchemas.get(expr.name)! };
      }
      const c = ec.constDeclsByName.get(expr.name);
      if (c?.type) return exportIrType(c.type, '$', ec);
      return {};
    }
    case 'bin': {
      if (
        expr.op === '==' ||
        expr.op === '!=' ||
        expr.op === '<' ||
        expr.op === '<=' ||
        expr.op === '>' ||
        expr.op === '>=' ||
        expr.op === '&&' ||
        expr.op === '||' ||
        expr.op === 'matches' ||
        expr.op === 'in'
      ) {
        return { type: 'boolean' };
      }
      if (expr.op === '++') return { type: 'string' };
      if (
        expr.op === '+' ||
        expr.op === '-' ||
        expr.op === '*' ||
        expr.op === '/' ||
        expr.op === '%'
      ) {
        return { type: 'number' };
      }
      return {};
    }
    case 'un':
      return expr.op === '!' ? { type: 'boolean' } : { type: 'number' };
    case 'call': {
      if (expr.fn.e === 'name') {
        const fn = ec.funcDeclsByName.get(expr.fn.name);
        if (fn?.ret) return exportIrType(fn.ret, '$', ec);
      }
      if (
        expr.fn.e === 'member' &&
        expr.fn.x.e === 'member' &&
        expr.fn.x.x.e === 'name' &&
        expr.fn.x.x.name === 'std'
      ) {
        const mod = expr.fn.x.name;
        const fn = expr.fn.name;
        if (mod === 'string') {
          if (fn === 'contains' || fn === 'starts_with' || fn === 'ends_with')
            return { type: 'boolean' };
          if (fn === 'length') return { type: 'integer' };
          return { type: 'string' };
        }
        if (mod === 'array' && (fn === 'count' || fn === 'length')) return { type: 'integer' };
        if (mod === 'int') return { type: 'integer' };
        if (mod === 'float') return { type: 'number' };
      }
      return {};
    }
    default:
      return {};
  }
  return {};
}

function recordRuleWalk(member: IrMember, path: string, ec: ExportContext): void {
  if (member.m === 'assert') {
    ec.losses.push({
      kind: 'semantic_constraint',
      path,
      construct: `assert ${member.name}`,
      boundary: 'both',
      impact: 'lossy_roundtrip',
      detail: `assert "${member.name}" is evaluated by Decl engine and omitted from plain JSON Schema`,
    });
    if (exprHasReferrers(member.cond)) {
      ec.losses.push({
        kind: 'reverse_query',
        path,
        construct: '$referrers',
        boundary: 'both',
        impact: 'runtime_only',
        detail: `assert "${member.name}" uses reverse reference query $referrers(...)`,
      });
    }
  } else if (member.m === 'when') {
    ec.losses.push({
      kind: 'semantic_constraint',
      path,
      construct: 'when',
      boundary: 'both',
      impact: 'lossy_roundtrip',
      detail: 'conditional constraint block "when" is evaluated only by Decl engine',
    });
    if (exprHasReferrers(member.cond)) {
      ec.losses.push({
        kind: 'reverse_query',
        path,
        construct: '$referrers',
        boundary: 'both',
        impact: 'runtime_only',
        detail: 'when guard uses reverse reference query $referrers(...)',
      });
    }
    for (const sub of member.body) recordRuleWalk(sub, path, ec);
  }
}

function applyTailLoss(
  tail: IrElseTail | undefined,
  path: string,
  construct: string,
  ec: ExportContext,
): void {
  if (!tail) return;
  ec.losses.push({
    kind: 'semantic_constraint',
    path,
    construct,
    boundary: 'both',
    impact: 'lossy_roundtrip',
    detail: 'custom diagnostic else-tail message/reference is only produced by Decl engine',
  });
}

function typeDisplay(ty: IrType): string {
  if (ty.k === 'named') return ty.name;
  if (ty.k === 'prim') return ty.name;
  return ty.k;
}

function canMergePrimitiveArm(
  s: Record<string, unknown>,
): s is { type: string; [k: string]: unknown } {
  return typeof s.type === 'string' && !('$ref' in s);
}

function exportIrType(ty: IrType, path: string, ec: ExportContext): Record<string, unknown> {
  switch (ty.k) {
    case 'prim': {
      switch (ty.name) {
        case 'string':
          return { type: 'string' };
        case 'bool':
          return { type: 'boolean' };
        case 'null':
          return { type: 'null' };
        case 'float':
          return { type: 'number' };
        case 'int': {
          if (ec.bigintJson === 'string-pattern') {
            return {
              type: 'string',
              pattern: INT_STRING_PATTERN,
              ...(ec.embed ? { 'x-decl-type': ty } : {}),
            };
          }
          ec.losses.push({
            kind: 'int64_precision',
            path,
            construct: 'int',
            boundary: 'both',
            impact: 'runtime_only',
            detail: 'arbitrary-precision Decl int is narrowed to JSON integer',
          });
          return {
            type: 'integer',
            ...(ec.embed ? { 'x-decl-type': ty } : {}),
          };
        }
        case 'uint': {
          if (ec.bigintJson === 'string-pattern') {
            return {
              type: 'string',
              pattern: UINT_STRING_PATTERN,
              ...(ec.embed ? { 'x-decl-type': ty } : {}),
            };
          }
          ec.losses.push({
            kind: 'int64_precision',
            path,
            construct: 'uint',
            boundary: 'both',
            impact: 'runtime_only',
            detail: 'arbitrary-precision Decl uint is narrowed to non-negative JSON integer',
          });
          return {
            type: 'integer',
            minimum: 0,
            ...(ec.embed ? { 'x-decl-type': ty } : {}),
          };
        }
        default:
          return {};
      }
    }
    case 'lit': {
      const sv = scalarToJsValue(ty.value);
      if (!sv.ok) {
        if (ec.bigintJson === 'string-pattern' && ty.value.k === 'int') {
          return {
            const: ty.value.v,
            ...(ec.embed ? { 'x-decl-type': ty } : {}),
          };
        }
        ec.losses.push({
          kind: 'int64_precision',
          path,
          construct: 'int_literal',
          boundary: 'both',
          impact: 'lossy_roundtrip',
          detail: sv.detail,
        });
        return {
          const: Number(BigInt(ty.value.k === 'int' ? ty.value.v : '0')),
          ...(ec.embed ? { 'x-decl-type': ty } : {}),
        };
      }
      if (ec.embed && ty.value.k === 'float') {
        return { const: sv.value, 'x-decl-type': ty };
      }
      return { const: sv.value };
    }
    case 'pattern': {
      let expanded = ty.re;
      let interpolated = false;
      if (/\$\{[^}]*\}/.test(ty.re)) {
        interpolated = true;
        try {
          expanded = ec.env.expandPattern(ty.re);
        } catch {
          expanded = ty.re;
        }
      }
      return {
        type: 'string',
        pattern: expanded,
        ...(ec.embed && interpolated ? { 'x-decl-type': ty } : {}),
      };
    }
    case 'range': {
      if (
        ty.lo.k === 'int' ||
        ty.hi.k === 'int' ||
        (ty.lo.k === 'const' && typeof ec.env.constNum(ty.lo.name) === 'bigint')
      ) {
        const loB = resolveIntBound(ty.lo, ec.env);
        const hiB = resolveIntBound(ty.hi, ec.env);
        const out: Record<string, unknown> = { type: 'integer' };
        let unsafePrecision = false;
        if (loB !== undefined) {
          if (isSafeInt(loB)) out.minimum = Number(loB);
          else unsafePrecision = true;
        }
        if (hiB !== undefined) {
          if (isSafeInt(hiB)) {
            if (ty.excl) out.exclusiveMaximum = Number(hiB);
            else out.maximum = Number(hiB);
          } else {
            unsafePrecision = true;
          }
        }
        if (unsafePrecision || loB === undefined || hiB === undefined) {
          ec.losses.push({
            kind: 'int64_precision',
            path,
            construct: 'int_range',
            boundary: 'both',
            impact: 'runtime_only',
            detail: 'integer range bounds exceed JSON safe integer range',
          });
        }
        if (ec.embed && (ty.lo.k === 'const' || ty.hi.k === 'const' || unsafePrecision)) {
          out['x-decl-type'] = ty;
        }
        return out;
      }
      const loF = resolveFloatBound(ty.lo, ec.env);
      const hiF = resolveFloatBound(ty.hi, ec.env);
      const out: Record<string, unknown> = { type: 'number' };
      if (loF !== undefined) out.minimum = loF;
      if (hiF !== undefined) {
        if (ty.excl) out.exclusiveMaximum = hiF;
        else out.maximum = hiF;
      }
      if (
        ec.embed &&
        (ty.lo.k === 'const' || ty.hi.k === 'const' || ty.lo.k === 'float' || ty.hi.k === 'float')
      ) {
        out['x-decl-type'] = ty;
      }
      return out;
    }
    case 'array': {
      const out: Record<string, unknown> = {
        type: 'array',
        items: exportIrType(ty.elem, `${path}[]`, ec),
      };
      if (ty.lo) {
        const lo = resolveIntBound(ty.lo, ec.env);
        if (lo !== undefined && isSafeInt(lo)) out.minItems = Number(lo);
      }
      if (ty.hi) {
        const hi = resolveIntBound(ty.hi, ec.env);
        if (hi !== undefined && isSafeInt(hi)) {
          out.maxItems = ty.excl ? Number(hi) - 1 : Number(hi);
        }
      }
      if (
        ec.embed &&
        ((ty.lo && ty.lo.k === 'const') || (ty.hi && ty.hi.k === 'const') || ty.excl)
      ) {
        out['x-decl-type'] = ty;
      }
      return out;
    }
    case 'map': {
      const valSchema = exportIrType(ty.val, `${path}[*]`, ec);
      const isPlainStringKey = ty.key.k === 'prim' && ty.key.name === 'string';
      const out: Record<string, unknown> = {
        type: 'object',
        additionalProperties: valSchema,
      };
      if (!isPlainStringKey) {
        out.propertyNames = exportIrType(ty.key, `${path}<key>`, ec);
      }
      if (ec.embed && !isPlainStringKey) {
        out['x-decl-type'] = ty;
      }
      return out;
    }
    case 'union': {
      if (ty.arms.length > 0 && ty.arms.every((a) => a.k === 'lit')) {
        const enumVals: unknown[] = [];
        let exact = true;
        for (const a of ty.arms) {
          if (a.k === 'lit') {
            const sv = scalarToJsValue(a.value);
            if (!sv.ok) {
              exact = false;
              ec.losses.push({
                kind: 'int64_precision',
                path,
                construct: 'int_enum',
                boundary: 'both',
                impact: 'lossy_roundtrip',
                detail: sv.detail,
              });
              enumVals.push(Number(BigInt(a.value.k === 'int' ? a.value.v : '0')));
            } else {
              enumVals.push(sv.value);
            }
          }
        }
        return {
          enum: enumVals,
          ...(ec.embed && (!exact || ty.arms.some((a) => a.k === 'lit' && a.value.k === 'float'))
            ? { 'x-decl-type': ty }
            : {}),
        };
      }
      return {
        anyOf: ty.arms.map((a, idx) => exportIrType(a, `${path}|${idx}`, ec)),
      };
    }
    case 'isect': {
      const armSchemas = ty.arms.map((a) => exportIrType(a, path, ec));
      // Merge pure string intersections (`pattern` & `string` predicates)
      if (
        armSchemas.every(
          (s) =>
            canMergePrimitiveArm(s) && s.type === 'string' && !('enum' in s) && !('const' in s),
        )
      ) {
        const merged: Record<string, unknown> = { type: 'string' };
        let mergeOk = true;
        for (const s of armSchemas) {
          for (const [k, v] of Object.entries(s)) {
            if (k === 'type' || k.startsWith('x-decl-')) continue;
            if (k in merged && merged[k] !== v) {
              mergeOk = false;
              break;
            }
            merged[k] = v;
          }
          if (!mergeOk) break;
        }
        if (mergeOk) {
          if (ec.embed) merged['x-decl-type'] = ty;
          return merged;
        }
      }
      // Merge pure integer/number intersections
      if (
        armSchemas.every(
          (s) => canMergePrimitiveArm(s) && (s.type === 'integer' || s.type === 'number'),
        )
      ) {
        const targetType = armSchemas.every((s) => s.type === 'integer') ? 'integer' : 'number';
        const merged: Record<string, unknown> = { type: targetType };
        for (const s of armSchemas) {
          for (const [k, v] of Object.entries(s)) {
            if (k === 'type' || k.startsWith('x-decl-')) continue;
            if (k === 'minimum') {
              merged.minimum =
                typeof merged.minimum === 'number' ? Math.max(merged.minimum, v as number) : v;
            } else if (k === 'maximum') {
              merged.maximum =
                typeof merged.maximum === 'number' ? Math.min(merged.maximum, v as number) : v;
            } else if (!(k in merged)) {
              merged[k] = v;
            }
          }
        }
        if (ec.embed) merged['x-decl-type'] = ty;
        return merged;
      }
      return {
        allOf: ty.arms.map((a, idx) => exportIrType(a, `${path}&${idx}`, ec)),
        ...(ec.embed ? { 'x-decl-type': ty } : {}),
      };
    }
    case 'record': {
      const properties: Record<string, unknown> = {};
      const required: string[] = [];
      const memberSchemas = new Map<string, Record<string, unknown>>();
      const hiddenRules: IrMember[] = [];
      const constraintRules: IrMember[] = [];
      const derivedMeta: Record<string, { expr: IrExpr; type?: IrType }> = {};
      const defaultMeta: Record<string, { expr: IrExpr; type?: IrType }> = {};
      const memberOrder: string[] = [];

      for (const mem of ty.members) {
        if (mem.m === 'required' || mem.m === 'optional' || mem.m === 'defaulted') {
          memberOrder.push(`prop:${mem.name}`);
          const propPath = `${path}.${mem.name}`;
          const propSchema = exportIrType(mem.type, propPath, ec);
          const ann = annotationsMeta(mem.annotations);
          if (ann.description !== undefined) propSchema.description = ann.description;
          if (ann.deprecated) propSchema.deprecated = true;

          if (mem.m === 'required') {
            required.push(mem.name);
          } else if (mem.m === 'defaulted') {
            if (mem.expr.e === 'lit') {
              const sv = scalarToJsValue(mem.expr.value);
              if (sv.ok) {
                propSchema.default = sv.value;
              } else {
                ec.losses.push({
                  kind: 'int64_precision',
                  path: propPath,
                  construct: 'default',
                  boundary: 'input',
                  impact: 'lossy_roundtrip',
                  detail: sv.detail,
                });
              }
              if (ec.embed && mem.expr.value.k === 'float') {
                propSchema['x-decl-default'] = { expr: mem.expr };
              }
            } else {
              ec.losses.push({
                kind: 'computed_default',
                path: propPath,
                construct: 'default',
                boundary: 'input',
                impact: 'runtime_only',
                detail: `default for "${mem.name}" is computed dynamically and cannot be represented as a static JSON default`,
              });
              if (exprHasReferrers(mem.expr)) {
                ec.losses.push({
                  kind: 'reverse_query',
                  path: propPath,
                  construct: '$referrers',
                  boundary: 'both',
                  impact: 'runtime_only',
                  detail: `default expression for "${mem.name}" uses $referrers(...)`,
                });
              }
              if (ec.embed) {
                propSchema['x-decl-default'] = { expr: mem.expr };
              }
            }
            if (ec.boundary === 'output') {
              required.push(mem.name);
            }
            if (
              ec.embed &&
              !('x-decl-default' in propSchema) &&
              defaultMeta[mem.name] === undefined
            ) {
              defaultMeta[mem.name] = { expr: mem.expr, type: mem.type };
            }
          }
          properties[mem.name] = propSchema;
          memberSchemas.set(mem.name, propSchema);
        } else if (mem.m === 'derived') {
          memberOrder.push(`derived:${mem.name}`);
          const propPath = `${path}.${mem.name}`;
          ec.losses.push({
            kind: 'derived_computation',
            path: propPath,
            construct: `derived ${mem.name}`,
            boundary: 'both',
            impact: 'runtime_only',
            detail: `derived member "${mem.name}" is computed by Decl engine`,
          });
          if (exprHasReferrers(mem.expr)) {
            ec.losses.push({
              kind: 'reverse_query',
              path: propPath,
              construct: '$referrers',
              boundary: 'both',
              impact: 'runtime_only',
              detail: `derived member "${mem.name}" uses $referrers(...)`,
            });
          }
          const baseSchema = mem.type
            ? exportIrType(mem.type, propPath, ec)
            : inferExprJsonSchema(mem.expr, ec, memberSchemas);
          const ann = annotationsMeta(mem.annotations);
          const propSchema: Record<string, unknown> = {
            ...baseSchema,
            readOnly: true,
            ...(ann.description !== undefined ? { description: ann.description } : {}),
            ...(ann.deprecated ? { deprecated: true } : {}),
            ...(ec.embed
              ? {
                  'x-decl-derived': {
                    expr: mem.expr,
                    ...(mem.type ? { type: mem.type } : {}),
                    ...(mem.annotations ? { annotations: mem.annotations } : {}),
                  },
                }
              : {}),
          };
          properties[mem.name] = propSchema;
          memberSchemas.set(mem.name, propSchema);
          if (ec.boundary === 'output') {
            required.push(mem.name);
          }
          derivedMeta[mem.name] = { expr: mem.expr, ...(mem.type ? { type: mem.type } : {}) };
        } else if (mem.m === 'hidden') {
          memberOrder.push(`hidden:${mem.name}`);
          const propPath = `${path}.${mem.name}`;
          ec.losses.push({
            kind: 'hidden_member',
            path: propPath,
            construct: `hidden ${mem.name}`,
            boundary: 'both',
            impact: 'runtime_only',
            detail: `hidden member "${mem.name}" is omitted from serialized JSON output`,
          });
          if (exprHasReferrers(mem.expr)) {
            ec.losses.push({
              kind: 'reverse_query',
              path: propPath,
              construct: '$referrers',
              boundary: 'both',
              impact: 'runtime_only',
              detail: `hidden member "${mem.name}" uses $referrers(...)`,
            });
          }
          hiddenRules.push(mem);
        } else if (mem.m === 'context') {
          memberOrder.push(`context:${mem.variable}`);
          ec.losses.push({
            kind: 'semantic_constraint',
            path: `${path}.${mem.variable}`,
            construct: `context ${mem.variable}`,
            boundary: 'both',
            impact: 'lossy_roundtrip',
            detail: `inherited context binding "${mem.variable}" is Decl-only`,
          });
          constraintRules.push(mem);
        } else if (mem.m === 'assert') {
          memberOrder.push(`assert:${mem.name}`);
          recordRuleWalk(mem, path, ec);
          constraintRules.push(mem);
        } else if (mem.m === 'when') {
          memberOrder.push(`when:${constraintRules.length}`);
          recordRuleWalk(mem, path, ec);
          constraintRules.push(mem);
        }
      }

      const out: Record<string, unknown> = {
        type: 'object',
        properties,
      };
      if (required.length > 0) out.required = required;
      out.additionalProperties = ty.open ? true : false;
      if (ec.embed) {
        if (hiddenRules.length > 0) out['x-decl-hidden'] = hiddenRules;
        if (constraintRules.length > 0) out['x-decl-constraints'] = constraintRules;
        out['x-decl-member-order'] = ty.members;
      }
      return out;
    }
    case 'named': {
      if (ty.name === 'ref' && ty.args.length === 1) {
        const targetDisp = typeDisplay(ty.args[0]);
        ec.losses.push({
          kind: 'reference_target',
          path,
          construct: `ref<${targetDisp}>`,
          boundary: 'both',
          impact: 'lossy_roundtrip',
          detail: `typed reference target ref<${targetDisp}> is narrowed to canonical Decl path string`,
        });
        return {
          type: 'string',
          pattern: CANONICAL_REF_PATTERN,
          ...(ec.embed ? { 'x-decl-ref': { target: ty.args[0] } } : {}),
        };
      }
      if (ty.name === 'quantity' && ty.args.length === 1) {
        const dimDisp = typeDisplay(ty.args[0]);
        const units = extractUnitEnumForDimension(ty.args[0], ec.env);
        ec.losses.push({
          kind: 'unit_quantity',
          path,
          construct: `quantity<${dimDisp}>`,
          boundary: 'both',
          impact: 'lossy_roundtrip',
          detail: `dimensional quantity<${dimDisp}> is narrowed to { value, unit } without unit conversion arithmetic`,
        });
        return {
          type: 'object',
          properties: {
            value: { type: 'number' },
            unit: units ? { type: 'string', enum: units } : { type: 'string' },
          },
          required: ['value', 'unit'],
          additionalProperties: false,
          ...(ec.embed ? { 'x-decl-quantity': { dim: ty.args[0] } } : {}),
        };
      }
      if (ty.name === 'map' && ty.args.length === 2) {
        return exportIrType({ k: 'map', key: ty.args[0], val: ty.args[1] }, path, ec);
      }

      // Named primitive with predicates (e.g. `int` with `std.int.at_least`, `string` with `length`, `float` with bounds)
      if (
        (ty.name === 'int' || ty.name === 'uint' || ty.name === 'float' || ty.name === 'string') &&
        ty.args.length === 0 &&
        !ty.ext
      ) {
        if (!ty.preds || ty.preds.length === 0) {
          return exportIrType({ k: 'prim', name: ty.name }, path, ec);
        }
        if (ty.name === 'int') {
          let lo: bigint | undefined;
          let hi: bigint | undefined;
          let hasUnnarrowedPred = false;
          for (const pred of ty.preds) {
            const matched = matchIntPred(pred);
            if (!matched) {
              hasUnnarrowedPred = true;
            } else if (matched.op === '>=') {
              lo = lo === undefined || matched.value > lo ? matched.value : lo;
            } else {
              hi = hi === undefined || matched.value < hi ? matched.value : hi;
            }
          }
          if (hasUnnarrowedPred) {
            ec.losses.push({
              kind: 'semantic_constraint',
              path,
              construct: 'int refinement',
              boundary: 'both',
              impact: 'lossy_roundtrip',
              detail: 'custom integer refinement predicate cannot be expressed in JSON Schema',
            });
          }
          if (ec.bigintJson === 'string-pattern') {
            return {
              type: 'string',
              pattern: lo !== undefined && lo >= 0n ? UINT_STRING_PATTERN : INT_STRING_PATTERN,
              ...(ec.embed ? { 'x-decl-type': ty } : {}),
            };
          }
          const out: Record<string, unknown> = { type: 'integer' };
          let safeAll = true;
          if (lo !== undefined) {
            if (isSafeInt(lo)) out.minimum = Number(lo);
            else safeAll = false;
          }
          if (hi !== undefined) {
            if (isSafeInt(hi)) out.maximum = Number(hi);
            else safeAll = false;
          }
          if (!safeAll || lo === undefined || hi === undefined) {
            ec.losses.push({
              kind: 'int64_precision',
              path,
              construct: lo !== undefined && lo === 0n && hi === undefined ? 'uint' : 'int',
              boundary: 'both',
              impact: 'runtime_only',
              detail: 'arbitrary-precision Decl integer is narrowed to JSON integer',
            });
          }
          if (ec.embed) out['x-decl-type'] = ty;
          return out;
        }
        if (ty.name === 'string') {
          const out: Record<string, unknown> = { type: 'string' };
          let hasUnnarrowed = false;
          for (const pred of ty.preds) {
            const matched = matchStringLengthPred(pred);
            if (!matched) {
              hasUnnarrowed = true;
            } else if (matched.op === '>=') {
              out.minLength =
                typeof out.minLength === 'number'
                  ? Math.max(out.minLength, matched.value)
                  : matched.value;
            } else {
              out.maxLength =
                typeof out.maxLength === 'number'
                  ? Math.min(out.maxLength, matched.value)
                  : matched.value;
            }
          }
          if (hasUnnarrowed) {
            ec.losses.push({
              kind: 'semantic_constraint',
              path,
              construct: 'string refinement',
              boundary: 'both',
              impact: 'lossy_roundtrip',
              detail: 'custom string refinement predicate cannot be expressed in JSON Schema',
            });
          }
          if (ec.embed) out['x-decl-type'] = ty;
          return out;
        }
        if (ty.name === 'float') {
          const out: Record<string, unknown> = { type: 'number' };
          let hasUnnarrowed = false;
          for (const pred of ty.preds) {
            const matched = matchFloatPred(pred);
            if (!matched) {
              hasUnnarrowed = true;
            } else if (matched.op === '>=') {
              out.minimum = matched.value;
            } else if (matched.op === '<=') {
              out.maximum = matched.value;
            } else if (matched.op === '<') {
              out.exclusiveMaximum = matched.value;
            } else if (matched.op === '>') {
              out.exclusiveMinimum = matched.value;
            }
          }
          if (hasUnnarrowed) {
            ec.losses.push({
              kind: 'semantic_constraint',
              path,
              construct: 'float refinement',
              boundary: 'both',
              impact: 'lossy_roundtrip',
              detail: 'custom float refinement predicate cannot be expressed in JSON Schema',
            });
          }
          if (ec.embed) out['x-decl-type'] = ty;
          return out;
        }
      }

      // Named type reference to `$defs/<name>`
      if (ty.args.length === 0 && !ty.ext && (!ty.preds || ty.preds.length === 0)) {
        if (ec.anonRootName && ty.name === ec.anonRootName && ec.typeDeclsByName.has(ty.name)) {
          return exportIrType(ec.typeDeclsByName.get(ty.name)!.type, '$', ec);
        }
        if (ec.typeDeclsByName.has(ty.name)) {
          return { $ref: `#/$defs/${ty.name}` };
        }
      }

      // Refinement or extension around a named or inline base
      if (ty.ext || (ty.preds && ty.preds.length > 0)) {
        let baseSchema: Record<string, unknown>;
        if (ty.ext && ty.name === '__RefineBase') {
          baseSchema = exportIrType(ty.ext, path, ec);
        } else {
          const baseTy: IrType = { k: 'named', name: ty.name, args: ty.args };
          baseSchema = exportIrType(baseTy, path, ec);
        }
        if (ty.preds && ty.preds.length > 0) {
          ec.losses.push({
            kind: 'semantic_constraint',
            path,
            construct: `refinement ${ty.name}`,
            boundary: 'both',
            impact: 'lossy_roundtrip',
            detail: `type refinement predicate(s) on ${ty.name} cannot be represented in JSON Schema`,
          });
        }
        if (ty.ext && ty.name !== '__RefineBase') {
          const extSchema = exportIrType(ty.ext, path, ec);
          return {
            allOf: [baseSchema, extSchema],
            ...(ec.embed ? { 'x-decl-type': ty } : {}),
          };
        }
        return {
          ...baseSchema,
          ...(ec.embed ? { 'x-decl-type': ty } : {}),
        };
      }

      if (ec.embed) {
        return { 'x-decl-type': ty };
      }
      return {};
    }
    case 'func':
      ec.losses.push({
        kind: 'semantic_constraint',
        path,
        construct: 'function type',
        boundary: 'both',
        impact: 'rejected',
        detail: 'function types cannot be serialized to JSON Schema',
      });
      return ec.embed ? { 'x-decl-type': ty } : {};
  }
}

export function toJsonSchema(
  target: CompiledSchema<any, any> | CompiledModel | TSchema<any, any, any>,
  options?: ToJsonSchemaOptions,
): JsonSchemaResult {
  const lossPolicy: LossPolicy = options?.lossPolicy ?? 'report';
  const boundary: 'input' | 'output' = options?.boundary ?? 'input';
  const bigintJson: 'number' | 'string-pattern' = options?.bigintJson ?? 'number';
  const embed = lossPolicy === 'embed';

  let compiledModel: CompiledModel;
  let anonRootName: string | undefined;

  if (target instanceof CompiledSchema) {
    compiledModel = target.model();
    const entryMod = compiledModel.envelope.modules.find(
      (m) => m.id === compiledModel.envelope.entry,
    );
    const hasAnonRoot = entryMod?.declarations.some((d) => d.d === 'type' && d.name === '__Root');
    if (hasAnonRoot) anonRootName = '__Root';
  } else if (target instanceof CompiledModel) {
    compiledModel = target;
    const entryMod = compiledModel.envelope.modules.find(
      (m) => m.id === compiledModel.envelope.entry,
    );
    const hasAnonRoot = entryMod?.declarations.some((d) => d.d === 'type' && d.name === '__Root');
    if (
      hasAnonRoot &&
      entryMod?.declarations.some((d) => d.d === 'input' && d.name === '__value')
    ) {
      anonRootName = '__Root';
    }
  } else if (target && typeof target === 'object' && SchemaKind in target) {
    const compiled = TypeCompiler.compile(target);
    return toJsonSchema(compiled, options);
  } else {
    throw new Error('toJsonSchema expects CompiledSchema, CompiledModel, or TSchema');
  }

  const envelope = normalizeEnvelope(compiledModel.envelope);
  const entryMod = envelope.modules.find((m) => m.id === envelope.entry) ?? envelope.modules[0];
  const typeDeclsByName = new Map<string, Extract<IrDecl, { d: 'type' }>>();
  const funcDeclsByName = new Map<string, Extract<IrDecl, { d: 'func' }>>();
  const constDeclsByName = new Map<string, Extract<IrDecl, { d: 'const' }>>();
  const inputs: Extract<IrDecl, { d: 'input' }>[] = [];
  const outputs: Extract<IrDecl, { d: 'output' }>[] = [];

  for (const mod of envelope.modules) {
    for (const decl of mod.declarations) {
      if (decl.d === 'type') {
        if (!typeDeclsByName.has(decl.name) || mod.id === entryMod.id) {
          typeDeclsByName.set(decl.name, decl);
        }
      } else if (decl.d === 'func' && mod.id === entryMod.id) {
        funcDeclsByName.set(decl.name, decl);
      } else if (decl.d === 'const' && mod.id === entryMod.id) {
        constDeclsByName.set(decl.name, decl);
      } else if (decl.d === 'input' && mod.id === entryMod.id) {
        inputs.push(decl);
      } else if (decl.d === 'output' && mod.id === entryMod.id) {
        outputs.push(decl);
      }
    }
  }

  const ec: ExportContext = {
    env: compiledModel.linkedEntry.env,
    envelope,
    entryMod,
    boundary,
    lossPolicy,
    bigintJson,
    embed,
    typeDeclsByName,
    funcDeclsByName,
    constDeclsByName,
    losses: [],
    anonRootName,
  };

  // Export all named types (excluding internal `__Root` and generic templates) into `$defs`.
  const defs: Record<string, Record<string, unknown>> = {};
  for (const [name, tdecl] of typeDeclsByName) {
    if (anonRootName && name === anonRootName) continue;
    if (tdecl.params && tdecl.params.length > 0) continue;
    const defPath = name;
    const defSchema = exportIrType(tdecl.type, defPath, ec);
    const ann = annotationsMeta(tdecl.annotations);
    if (ann.description !== undefined) defSchema.description = ann.description;
    if (ann.deprecated) defSchema.deprecated = true;
    applyTailLoss(tdecl.tail, defPath, `type ${name} else`, ec);
    if (embed) {
      const declMeta: Record<string, unknown> = {};
      if (tdecl.exported !== undefined) declMeta.exported = tdecl.exported;
      if (tdecl.tail) declMeta.tail = tdecl.tail;
      if (tdecl.annotations) declMeta.annotations = tdecl.annotations;
      if (Object.keys(declMeta).length > 0) defSchema['x-decl-meta'] = declMeta;
    }
    defs[name] = defSchema;
  }

  // Choose root schema
  let rootBody: Record<string, unknown> = {};
  let rootMeta: {
    description?: string;
    deprecated?: boolean;
    annotations?: IrAnnotation[];
    tail?: IrElseTail;
    name?: string;
  } = {};

  if (options?.rootType) {
    const tdecl = typeDeclsByName.get(options.rootType);
    if (!tdecl) {
      throw new Error(`toJsonSchema: unknown rootType "${options.rootType}"`);
    }
    rootBody = { $ref: `#/$defs/${options.rootType}` };
  } else if (anonRootName && typeDeclsByName.has(anonRootName)) {
    const tdecl = typeDeclsByName.get(anonRootName)!;
    rootBody = exportIrType(tdecl.type, '$', ec);
    rootMeta = {
      ...annotationsMeta(tdecl.annotations),
      annotations: tdecl.annotations,
      tail: tdecl.tail,
      name: anonRootName,
    };
    applyTailLoss(tdecl.tail, '$', 'root else', ec);
  } else if (boundary === 'output' && outputs.length === 1) {
    const o = outputs[0];
    rootBody =
      o.type.k === 'named' && typeDeclsByName.has(o.type.name)
        ? { $ref: `#/$defs/${o.type.name}` }
        : exportIrType(o.type, '$', ec);
  } else if (inputs.length === 1) {
    const inp = inputs[0];
    rootBody =
      inp.type.k === 'named' && typeDeclsByName.has(inp.type.name)
        ? { $ref: `#/$defs/${inp.type.name}` }
        : exportIrType(inp.type, '$', ec);
  } else if (inputs.length > 1) {
    const props: Record<string, unknown> = {};
    const req: string[] = [];
    for (const inp of inputs) {
      props[inp.name] = exportIrType(inp.type, `$.${inp.name}`, ec);
      req.push(inp.name);
    }
    rootBody = { type: 'object', properties: props, required: req, additionalProperties: false };
  } else if (outputs.length === 1) {
    const o = outputs[0];
    rootBody = exportIrType(o.type, '$', ec);
  } else if (typeDeclsByName.size > 0) {
    const lastKey = [...typeDeclsByName.keys()].pop()!;
    rootBody = { $ref: `#/$defs/${lastKey}` };
  }

  const schema: Record<string, unknown> = {
    $schema: DRAFT_2020_12_SCHEMA_URI,
    ...(options?.title !== undefined ? { title: options.title } : {}),
    ...(rootMeta.description !== undefined ? { description: rootMeta.description } : {}),
    ...(rootMeta.deprecated ? { deprecated: true } : {}),
    ...rootBody,
  };
  if (Object.keys(defs).length > 0) {
    schema.$defs = defs;
  }

  if (embed) {
    schema['x-decl-version'] = IR_VERSION;
    schema['x-decl-entry'] = envelope.entry;
    if (envelope.extensions.length > 0) {
      schema['x-decl-extensions'] = envelope.extensions;
    }
    schema['x-decl-module'] = {
      id: entryMod.id,
      declarations: entryMod.declarations.map((d) => ({
        d: d.d,
        name: 'name' in d ? d.name : undefined,
        ...(d.d === 'type' ? { generic: Boolean(d.params && d.params.length > 0) } : {}),
      })),
    };
    const nonTypeDecls = entryMod.declarations.filter(
      (d) => d.d !== 'type' || (d.params && d.params.length > 0),
    );
    if (nonTypeDecls.length > 0) {
      schema['x-decl-decls'] = nonTypeDecls;
    }
    if (anonRootName && rootMeta.name === anonRootName) {
      const rootDecl = typeDeclsByName.get(anonRootName)!;
      schema['x-decl-anon-root'] = {
        name: anonRootName,
        ...(rootDecl.exported !== undefined ? { exported: rootDecl.exported } : {}),
        ...(rootDecl.annotations ? { annotations: rootDecl.annotations } : {}),
        ...(rootDecl.tail ? { tail: rootDecl.tail } : {}),
      };
    }
    if (envelope.modules.length > 1) {
      schema['x-decl-extra-modules'] = envelope.modules.filter((m) => m.id !== entryMod.id);
    }
  }

  const sortedLosses = sortLosses(ec.losses);
  const fidelity: Fidelity = sortedLosses.length === 0 ? 'exact' : 'narrowed';

  if (lossPolicy === 'strict' && sortedLosses.length > 0) {
    throw new SchemaLossError(sortedLosses);
  }

  return { schema, losses: sortedLosses, fidelity };
}

// ---------------- Import: JSON Schema Draft 2020-12 -> Decl Model ----------------

function recoverMemberFromPropSchema(
  propName: string,
  propObj: Record<string, unknown>,
): IrMember | undefined {
  const derivedMeta = propObj['x-decl-derived'] as
    { expr: IrExpr; type?: IrType; annotations?: IrAnnotation[] } | undefined;
  if (derivedMeta && typeof derivedMeta === 'object' && derivedMeta.expr) {
    return {
      m: 'derived',
      name: propName,
      ...(derivedMeta.type ? { type: derivedMeta.type } : {}),
      expr: derivedMeta.expr,
      ...(derivedMeta.annotations ? { annotations: derivedMeta.annotations } : {}),
    };
  }
  return undefined;
}

function reconstructIrTypeFromEmbed(
  node: Record<string, unknown>,
  ic: ImportContext,
  path: string,
): IrType {
  if ('x-decl-type' in node && node['x-decl-type'] && typeof node['x-decl-type'] === 'object') {
    return node['x-decl-type'] as IrType;
  }
  if ('x-decl-ref' in node && node['x-decl-ref'] && typeof node['x-decl-ref'] === 'object') {
    const r = node['x-decl-ref'] as { target: IrType };
    return { k: 'named', name: 'ref', args: [r.target] };
  }
  if (
    'x-decl-quantity' in node &&
    node['x-decl-quantity'] &&
    typeof node['x-decl-quantity'] === 'object'
  ) {
    const q = node['x-decl-quantity'] as { dim: IrType };
    return { k: 'named', name: 'quantity', args: [q.dim] };
  }
  if (typeof node.$ref === 'string' && node.$ref.startsWith('#/$defs/')) {
    return { k: 'named', name: node.$ref.slice('#/$defs/'.length), args: [] };
  }
  if ('const' in node) {
    return { k: 'lit', value: jsScalarToIr(node.const) };
  }
  if (Array.isArray(node.enum)) {
    return {
      k: 'union',
      arms: node.enum.map((v) => ({ k: 'lit', value: jsScalarToIr(v) })),
    };
  }
  if (Array.isArray(node.anyOf)) {
    return {
      k: 'union',
      arms: node.anyOf.map((a, idx) =>
        reconstructIrTypeFromEmbed(a as Record<string, unknown>, ic, `${path}|${idx}`),
      ),
    };
  }
  if (Array.isArray(node.allOf)) {
    return {
      k: 'isect',
      arms: node.allOf.map((a, idx) =>
        reconstructIrTypeFromEmbed(a as Record<string, unknown>, ic, `${path}&${idx}`),
      ),
    };
  }
  if (node.type === 'array' || ('items' in node && node.items && typeof node.items === 'object')) {
    const elem =
      'items' in node && node.items && typeof node.items === 'object'
        ? reconstructIrTypeFromEmbed(node.items as Record<string, unknown>, ic, `${path}[]`)
        : ({ k: 'prim', name: 'string' } as IrType);
    const out: Extract<IrType, { k: 'array' }> = { k: 'array', elem };
    if (typeof node.minItems === 'number')
      out.lo = { k: 'int', v: BigInt(node.minItems).toString() };
    if (typeof node.maxItems === 'number')
      out.hi = { k: 'int', v: BigInt(node.maxItems).toString() };
    return out;
  }
  if (node.type === 'object' && Array.isArray(node['x-decl-member-order'])) {
    const props = (node.properties as Record<string, Record<string, unknown>> | undefined) ?? {};
    const rawOrder = node['x-decl-member-order'] as IrMember[];
    const hiddenMap = new Map<string, IrMember>();
    if (Array.isArray(node['x-decl-hidden'])) {
      for (const hm of node['x-decl-hidden'] as IrMember[]) {
        if ('name' in hm) hiddenMap.set(hm.name, hm);
      }
    }
    const members: IrMember[] = rawOrder.map((origMem) => {
      if (origMem.m === 'hidden') {
        return hiddenMap.get(origMem.name) ?? origMem;
      }
      if (origMem.m === 'derived') {
        const pObj = props[origMem.name];
        const recovered = pObj ? recoverMemberFromPropSchema(origMem.name, pObj) : undefined;
        return recovered ?? origMem;
      }
      if (origMem.m === 'required' || origMem.m === 'optional' || origMem.m === 'defaulted') {
        const pObj = props[origMem.name];
        if (!pObj) return origMem;
        const innerTy = reconstructIrTypeFromEmbed(pObj, ic, `${path}.${origMem.name}`);
        if (origMem.m === 'defaulted') {
          const dfltMeta = pObj['x-decl-default'] as { expr: IrExpr } | undefined;
          const expr =
            dfltMeta?.expr ??
            ('default' in pObj
              ? { e: 'lit' as const, value: jsScalarToIr(pObj.default) }
              : origMem.expr);
          return {
            m: 'defaulted',
            name: origMem.name,
            type: innerTy,
            expr,
            ...(origMem.annotations ? { annotations: origMem.annotations } : {}),
          };
        }
        return {
          m: origMem.m,
          name: origMem.name,
          type: innerTy,
          ...(origMem.annotations ? { annotations: origMem.annotations } : {}),
        };
      }
      return origMem;
    });
    return {
      k: 'record',
      members,
      open: Boolean(node.additionalProperties === true),
    };
  }
  if (
    node.type === 'object' &&
    !('properties' in node) &&
    node.additionalProperties &&
    typeof node.additionalProperties === 'object'
  ) {
    const keyTy: IrType =
      node.propertyNames && typeof node.propertyNames === 'object'
        ? reconstructIrTypeFromEmbed(
            node.propertyNames as Record<string, unknown>,
            ic,
            `${path}<key>`,
          )
        : { k: 'prim', name: 'string' };
    const valTy = reconstructIrTypeFromEmbed(
      node.additionalProperties as Record<string, unknown>,
      ic,
      `${path}[*]`,
    );
    return { k: 'map', key: keyTy, val: valTy };
  }
  return convertForeignJsonSchema(node, path, ic);
}

function jsScalarToIr(v: unknown): IrScalar {
  if (v === null) return { k: 'null' };
  if (typeof v === 'boolean') return { k: 'bool', v };
  if (typeof v === 'string') return { k: 'string', v };
  if (typeof v === 'number') {
    if (Number.isInteger(v) && Number.isSafeInteger(v)) {
      return { k: 'int', v: String(Object.is(v, -0) ? 0 : v) };
    }
    return { k: 'float', v: canonicalFloat(v) };
  }
  throw new Error(`non-scalar JSON literal in schema: ${typeof v}`);
}

type ImportContext = {
  rootSchema: Record<string, unknown>;
  losses: SchemaLoss[];
  defsByName: Map<string, Record<string, unknown>>;
  resolvedTypeNames: Set<string>;
};

function convertForeignJsonSchema(nodeRaw: unknown, path: string, ic: ImportContext): IrType {
  if (typeof nodeRaw === 'boolean') {
    if (nodeRaw === false) {
      ic.losses.push({
        kind: 'unsupported_combinator',
        path,
        construct: 'false schema',
        boundary: 'both',
        impact: 'rejected',
        detail: 'boolean false schema (never valid) has no direct Decl type equivalent',
      });
    }
    return {
      k: 'union',
      arms: [
        { k: 'prim', name: 'string' },
        { k: 'prim', name: 'int' },
        { k: 'prim', name: 'float' },
        { k: 'prim', name: 'bool' },
        { k: 'prim', name: 'null' },
        { k: 'array', elem: { k: 'prim', name: 'string' } },
        { k: 'record', members: [], open: true },
      ],
    };
  }
  if (!nodeRaw || typeof nodeRaw !== 'object' || Array.isArray(nodeRaw)) {
    ic.losses.push({
      kind: 'unsupported_combinator',
      path,
      construct: 'invalid schema node',
      boundary: 'both',
      impact: 'rejected',
      detail: 'expected JSON Schema object or boolean',
    });
    return { k: 'prim', name: 'string' };
  }
  const node = nodeRaw as Record<string, unknown>;

  // Unsupported Draft 2020-12 combinators
  const unsupportedKeys = [
    'not',
    'if',
    'then',
    'else',
    'dependentSchemas',
    'dependentRequired',
    'dependencies',
    'patternProperties',
    'unevaluatedProperties',
    'unevaluatedItems',
    'contains',
    'minContains',
    'maxContains',
    'prefixItems',
    'multipleOf',
  ];
  for (const uk of unsupportedKeys) {
    if (uk in node) {
      ic.losses.push({
        kind: 'unsupported_combinator',
        path,
        construct: uk,
        boundary: 'both',
        impact: 'lossy_roundtrip',
        detail: `JSON Schema keyword "${uk}" is not supported directly by Decl structural types`,
      });
    }
  }
  if (node.uniqueItems === true) {
    ic.losses.push({
      kind: 'unsupported_combinator',
      path,
      construct: 'uniqueItems',
      boundary: 'both',
      impact: 'lossy_roundtrip',
      detail: 'JSON Schema "uniqueItems: true" is not enforced structurally by Decl arrays',
    });
  }

  // `$ref`
  if (typeof node.$ref === 'string') {
    const refStr = node.$ref;
    if (refStr.startsWith('#/$defs/')) {
      const targetName = refStr.slice('#/$defs/'.length);
      if (!targetName.includes('/') && ic.defsByName.has(targetName)) {
        return { k: 'named', name: targetName, args: [] };
      }
    } else if (refStr.startsWith('#/definitions/')) {
      const targetName = refStr.slice('#/definitions/'.length);
      if (!targetName.includes('/') && ic.defsByName.has(targetName)) {
        return { k: 'named', name: targetName, args: [] };
      }
    }
    ic.losses.push({
      kind: 'unsupported_combinator',
      path,
      construct: `$ref ${refStr}`,
      boundary: 'both',
      impact: 'rejected',
      detail: `external or unsupported JSON Pointer $ref "${refStr}" cannot be linked in Decl`,
    });
    return { k: 'prim', name: 'string' };
  }

  // `const`
  if ('const' in node) {
    const cv = node.const;
    if (
      cv === null ||
      typeof cv === 'boolean' ||
      typeof cv === 'string' ||
      typeof cv === 'number'
    ) {
      return { k: 'lit', value: jsScalarToIr(cv) };
    }
    ic.losses.push({
      kind: 'unsupported_combinator',
      path,
      construct: 'const object/array',
      boundary: 'both',
      impact: 'lossy_roundtrip',
      detail: 'non-scalar JSON Schema "const" cannot be lowered to a literal scalar type',
    });
    return { k: 'record', members: [], open: true };
  }

  // `enum`
  if (Array.isArray(node.enum)) {
    const arms: IrType[] = [];
    for (const v of node.enum) {
      if (v === null || typeof v === 'boolean' || typeof v === 'string' || typeof v === 'number') {
        arms.push({ k: 'lit', value: jsScalarToIr(v) });
      } else {
        ic.losses.push({
          kind: 'unsupported_combinator',
          path,
          construct: 'enum non-scalar',
          boundary: 'both',
          impact: 'lossy_roundtrip',
          detail: 'non-scalar enum member omitted in Decl union',
        });
      }
    }
    return arms.length === 1
      ? arms[0]
      : { k: 'union', arms: arms.length > 0 ? arms : [{ k: 'prim', name: 'null' }] };
  }

  // `anyOf`
  if (Array.isArray(node.anyOf) && node.anyOf.length > 0) {
    const arms = node.anyOf.map((a, idx) =>
      convertForeignJsonSchema(a, `${path}.anyOf[${idx}]`, ic),
    );
    return arms.length === 1 ? arms[0] : { k: 'union', arms };
  }

  // `oneOf`
  if (Array.isArray(node.oneOf) && node.oneOf.length > 0) {
    ic.losses.push({
      kind: 'unsupported_combinator',
      path,
      construct: 'oneOf',
      boundary: 'both',
      impact: 'lossy_roundtrip',
      detail: 'JSON Schema exclusive "oneOf" is widened to Decl union type',
    });
    const arms = node.oneOf.map((a, idx) =>
      convertForeignJsonSchema(a, `${path}.oneOf[${idx}]`, ic),
    );
    return arms.length === 1 ? arms[0] : { k: 'union', arms };
  }

  // `allOf`
  if (Array.isArray(node.allOf) && node.allOf.length > 0) {
    const arms = node.allOf.map((a, idx) =>
      convertForeignJsonSchema(a, `${path}.allOf[${idx}]`, ic),
    );
    return arms.length === 1 ? arms[0] : { k: 'isect', arms };
  }

  // Array of types: `type: ['string', 'null']`
  if (Array.isArray(node.type)) {
    const arms = node.type.map((t) => convertForeignJsonSchema({ ...node, type: t }, path, ic));
    return arms.length === 1 ? arms[0] : { k: 'union', arms };
  }

  const tyName = typeof node.type === 'string' ? node.type : undefined;

  if (tyName === 'boolean') return { k: 'prim', name: 'bool' };
  if (tyName === 'null') return { k: 'prim', name: 'null' };

  if (
    tyName === 'string' ||
    typeof node.pattern === 'string' ||
    typeof node.minLength === 'number' ||
    typeof node.maxLength === 'number'
  ) {
    let patternIr: IrType | undefined;
    if (typeof node.pattern === 'string') {
      const pErr = patternError(node.pattern);
      if (pErr !== null) {
        ic.losses.push({
          kind: 'non_portable_regex',
          path,
          construct: 'pattern',
          boundary: 'both',
          impact: 'rejected',
          detail: `E4119: non-portable regex /${node.pattern}/: ${pErr}`,
        });
      } else {
        patternIr = { k: 'pattern', re: node.pattern };
      }
    }
    const preds: IrExpr[] = [];
    if (typeof node.minLength === 'number') {
      preds.push({
        e: 'lambda',
        params: ['_v0'],
        body: {
          e: 'bin',
          op: '>=',
          l: {
            e: 'call',
            fn: {
              e: 'member',
              x: { e: 'member', x: { e: 'name', name: 'std' }, name: 'string' },
              name: 'length',
            },
            args: [{ e: 'name', name: '_v0' }],
          },
          r: { e: 'lit', value: { k: 'int', v: BigInt(node.minLength).toString() } },
        },
      });
    }
    if (typeof node.maxLength === 'number') {
      preds.push({
        e: 'lambda',
        params: ['_v0'],
        body: {
          e: 'bin',
          op: '<=',
          l: {
            e: 'call',
            fn: {
              e: 'member',
              x: { e: 'member', x: { e: 'name', name: 'std' }, name: 'string' },
              name: 'length',
            },
            args: [{ e: 'name', name: '_v0' }],
          },
          r: { e: 'lit', value: { k: 'int', v: BigInt(node.maxLength).toString() } },
        },
      });
    }
    if (patternIr && preds.length > 0) {
      return { k: 'isect', arms: [patternIr, { k: 'named', name: 'string', args: [], preds }] };
    }
    if (patternIr) return patternIr;
    if (preds.length > 0) return { k: 'named', name: 'string', args: [], preds };
    return { k: 'prim', name: 'string' };
  }

  if (tyName === 'integer') {
    const lo =
      typeof node.exclusiveMinimum === 'number'
        ? BigInt(Math.floor(node.exclusiveMinimum)) + 1n
        : typeof node.minimum === 'number'
          ? BigInt(Math.ceil(node.minimum))
          : undefined;
    const excl = typeof node.exclusiveMaximum === 'number';
    const hi =
      typeof node.exclusiveMaximum === 'number'
        ? BigInt(Math.ceil(node.exclusiveMaximum))
        : typeof node.maximum === 'number'
          ? BigInt(Math.floor(node.maximum))
          : undefined;
    if (lo !== undefined && hi !== undefined) {
      return {
        k: 'range',
        lo: { k: 'int', v: lo.toString() },
        hi: { k: 'int', v: hi.toString() },
        excl,
      };
    }
    if (lo !== undefined || hi !== undefined) {
      const preds: IrExpr[] = [];
      if (lo !== undefined) {
        preds.push({
          e: 'call',
          fn: {
            e: 'member',
            x: { e: 'member', x: { e: 'name', name: 'std' }, name: 'int' },
            name: 'at_least',
          },
          args: [{ e: 'lit', value: { k: 'int', v: lo.toString() } }],
        });
      }
      if (hi !== undefined) {
        const adj = excl ? hi - 1n : hi;
        preds.push({
          e: 'call',
          fn: {
            e: 'member',
            x: { e: 'member', x: { e: 'name', name: 'std' }, name: 'int' },
            name: 'at_most',
          },
          args: [{ e: 'lit', value: { k: 'int', v: adj.toString() } }],
        });
      }
      return { k: 'named', name: 'int', args: [], preds };
    }
    return { k: 'prim', name: 'int' };
  }

  if (tyName === 'number') {
    const hasLo = typeof node.minimum === 'number' && typeof node.exclusiveMinimum !== 'number';
    const hasHi = typeof node.maximum === 'number' || typeof node.exclusiveMaximum === 'number';
    if (hasLo && hasHi && typeof node.minimum === 'number') {
      const excl = typeof node.exclusiveMaximum === 'number';
      const hiVal = excl ? (node.exclusiveMaximum as number) : (node.maximum as number);
      return {
        k: 'range',
        lo: { k: 'float', v: canonicalFloat(node.minimum) },
        hi: { k: 'float', v: canonicalFloat(hiVal) },
        excl,
      };
    }
    const preds: IrExpr[] = [];
    const mkPred = (op: '>=' | '<=' | '>' | '<', val: number): IrExpr => ({
      e: 'lambda',
      params: ['_v0'],
      body: {
        e: 'bin',
        op,
        l: { e: 'name', name: '_v0' },
        r: { e: 'lit', value: { k: 'float', v: canonicalFloat(val) } },
      },
    });
    if (typeof node.minimum === 'number') preds.push(mkPred('>=', node.minimum));
    if (typeof node.exclusiveMinimum === 'number') preds.push(mkPred('>', node.exclusiveMinimum));
    if (typeof node.maximum === 'number') preds.push(mkPred('<=', node.maximum));
    if (typeof node.exclusiveMaximum === 'number') preds.push(mkPred('<', node.exclusiveMaximum));
    return preds.length > 0
      ? { k: 'named', name: 'float', args: [], preds }
      : { k: 'prim', name: 'float' };
  }

  if (tyName === 'array' || 'items' in node) {
    const elem =
      'items' in node
        ? convertForeignJsonSchema(node.items, `${path}[]`, ic)
        : ({ k: 'prim', name: 'string' } as IrType);
    const out: Extract<IrType, { k: 'array' }> = { k: 'array', elem };
    if (typeof node.minItems === 'number')
      out.lo = { k: 'int', v: BigInt(node.minItems).toString() };
    if (typeof node.maxItems === 'number')
      out.hi = { k: 'int', v: BigInt(node.maxItems).toString() };
    return out;
  }

  if (tyName === 'object' || 'properties' in node || 'additionalProperties' in node) {
    const props = (node.properties as Record<string, unknown> | undefined) ?? undefined;
    const reqSet = new Set(Array.isArray(node.required) ? (node.required as string[]) : []);
    if (
      (!props || Object.keys(props).length === 0) &&
      node.additionalProperties &&
      typeof node.additionalProperties === 'object'
    ) {
      const keyTy: IrType =
        node.propertyNames && typeof node.propertyNames === 'object'
          ? convertForeignJsonSchema(node.propertyNames, `${path}<key>`, ic)
          : { k: 'prim', name: 'string' };
      const valTy = convertForeignJsonSchema(node.additionalProperties, `${path}[*]`, ic);
      return { k: 'map', key: keyTy, val: valTy };
    }
    const members: IrMember[] = [];
    for (const [k, v] of Object.entries(props ?? {})) {
      const propPath = `${path}.${k}`;
      const propObj =
        v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
      const ty = convertForeignJsonSchema(v, propPath, ic);
      const anns: IrAnnotation[] = [];
      if (typeof propObj.description === 'string') {
        anns.push({
          name: 'doc',
          args: [{ e: 'lit', value: { k: 'string', v: propObj.description } }],
        });
      }
      if (propObj.deprecated === true) {
        anns.push({ name: 'deprecated', args: [] });
      }
      if (reqSet.has(k)) {
        members.push({
          m: 'required',
          name: k,
          type: ty,
          ...(anns.length ? { annotations: anns } : {}),
        });
      } else if (
        'default' in propObj &&
        (propObj.default === null ||
          typeof propObj.default === 'boolean' ||
          typeof propObj.default === 'string' ||
          typeof propObj.default === 'number')
      ) {
        members.push({
          m: 'defaulted',
          name: k,
          type: ty,
          expr: { e: 'lit', value: jsScalarToIr(propObj.default) },
          ...(anns.length ? { annotations: anns } : {}),
        });
      } else {
        members.push({
          m: 'optional',
          name: k,
          type: ty,
          ...(anns.length ? { annotations: anns } : {}),
        });
      }
    }
    // Note: JSON Schema defaults `additionalProperties` to true if unspecified
    const open =
      node.additionalProperties === undefined ? true : Boolean(node.additionalProperties);
    return { k: 'record', members, open };
  }

  return { k: 'record', members: [], open: true };
}

function importEmbeddedSchema(
  schema: Record<string, unknown>,
  options?: FromJsonSchemaOptions,
): FromJsonSchemaResult {
  const entry = (schema['x-decl-entry'] as string | undefined) ?? options?.moduleId ?? '<schema>';
  const modMeta = schema['x-decl-module'] as
    { id: string; declarations: { d: string; name?: string; generic?: boolean }[] } | undefined;
  const defs = (schema.$defs as Record<string, Record<string, unknown>> | undefined) ?? {};
  const defsByName = new Map<string, Record<string, unknown>>();
  for (const [k, v] of Object.entries(defs)) {
    if (v && typeof v === 'object' && !Array.isArray(v)) defsByName.set(k, v);
  }
  const ic: ImportContext = {
    rootSchema: schema,
    losses: [],
    defsByName,
    resolvedTypeNames: new Set(),
  };
  const extraNonTypes = (schema['x-decl-decls'] as IrDecl[] | undefined) ?? [];
  const anonRoot = schema['x-decl-anon-root'] as
    | { name: string; exported?: boolean; annotations?: IrAnnotation[]; tail?: IrElseTail }
    | undefined;
  const extensions = (schema['x-decl-extensions'] as string[] | undefined) ?? [];
  const extraModules = (schema['x-decl-extra-modules'] as IrModule[] | undefined) ?? [];

  const nonTypeQueue = [...extraNonTypes];
  const takeNonType = (dKind: string, name?: string): IrDecl | undefined => {
    const idx = nonTypeQueue.findIndex(
      (item) => item.d === dKind && (name === undefined || ('name' in item && item.name === name)),
    );
    if (idx >= 0) {
      return nonTypeQueue.splice(idx, 1)[0];
    }
    return undefined;
  };

  const rebuildTypeDecl = (name: string): IrDecl => {
    if (anonRoot && name === anonRoot.name) {
      const rootTy = reconstructIrTypeFromEmbed(schema, ic, '$');
      return {
        d: 'type',
        name,
        type: rootTy,
        ...(anonRoot.tail ? { tail: anonRoot.tail } : {}),
        ...(anonRoot.annotations ? { annotations: anonRoot.annotations } : {}),
        ...(anonRoot.exported !== undefined ? { exported: anonRoot.exported } : {}),
      };
    }
    const defNode = defs[name];
    if (!defNode) {
      const fallback = takeNonType('type', name);
      if (fallback) return fallback;
      throw new Error(`fromJsonSchema: missing $defs entry "${name}"`);
    }
    const ty = reconstructIrTypeFromEmbed(defNode, ic, name);
    const meta =
      (defNode['x-decl-meta'] as
        { exported?: boolean; tail?: IrElseTail; annotations?: IrAnnotation[] } | undefined) ?? {};
    return {
      d: 'type',
      name,
      type: ty,
      ...(meta.tail ? { tail: meta.tail } : {}),
      ...(meta.annotations ? { annotations: meta.annotations } : {}),
      ...(meta.exported !== undefined ? { exported: meta.exported } : {}),
    };
  };

  const decls: IrDecl[] = [];
  if (modMeta && Array.isArray(modMeta.declarations)) {
    for (const item of modMeta.declarations) {
      if (item.d === 'type' && item.name && !item.generic) {
        decls.push(rebuildTypeDecl(item.name));
      } else {
        const nt = takeNonType(item.d, item.name);
        if (nt) decls.push(nt);
      }
    }
  } else {
    for (const name of Object.keys(defs)) {
      decls.push(rebuildTypeDecl(name));
    }
    decls.push(...nonTypeQueue);
  }

  const envelope: IrEnvelope = {
    ir_version: IR_VERSION,
    entry,
    modules: [{ id: modMeta?.id ?? entry, declarations: decls }, ...extraModules],
    extensions,
  };

  const compiled = compileModel(envelope);
  if (!compiled.ok || !compiled.model) {
    throw new Error(
      `fromJsonSchema: embedded IR compilation failed: ${compiled.diagnostics[0]?.message ?? 'error'}`,
    );
  }
  return {
    model: compiled.model,
    losses: [],
    fidelity: 'exact',
  };
}

export function fromJsonSchema(
  jsonSchema: Record<string, unknown>,
  options?: FromJsonSchemaOptions,
): FromJsonSchemaResult {
  const lossPolicy: LossPolicy = options?.lossPolicy ?? 'report';
  if (jsonSchema['x-decl-version'] === IR_VERSION) {
    return importEmbeddedSchema(jsonSchema, options);
  }

  const rawDefs =
    (jsonSchema.$defs as Record<string, Record<string, unknown>> | undefined) ??
    (jsonSchema.definitions as Record<string, Record<string, unknown>> | undefined) ??
    {};
  const defsByName = new Map<string, Record<string, unknown>>();
  for (const [k, v] of Object.entries(rawDefs)) {
    if (v && typeof v === 'object' && !Array.isArray(v)) defsByName.set(k, v);
  }

  const ic: ImportContext = {
    rootSchema: jsonSchema,
    losses: [],
    defsByName,
    resolvedTypeNames: new Set(),
  };

  const decls: IrDecl[] = [];
  for (const [name, defNode] of defsByName) {
    const ty = convertForeignJsonSchema(defNode, name, ic);
    const anns: IrAnnotation[] = [];
    if (typeof defNode.description === 'string') {
      anns.push({
        name: 'doc',
        args: [{ e: 'lit', value: { k: 'string', v: defNode.description } }],
      });
    }
    if (defNode.deprecated === true) anns.push({ name: 'deprecated', args: [] });
    decls.push({
      d: 'type',
      name,
      type: ty,
      ...(anns.length ? { annotations: anns } : {}),
      exported: true,
    });
  }

  let rootTypeRef: IrType;
  if (typeof jsonSchema.$ref === 'string' && jsonSchema.$ref.startsWith('#/$defs/')) {
    const targetName = jsonSchema.$ref.slice('#/$defs/'.length);
    if (!targetName.includes('/') && defsByName.has(targetName)) {
      rootTypeRef = { k: 'named', name: targetName, args: [] };
    } else {
      rootTypeRef = convertForeignJsonSchema(jsonSchema, '$', ic);
    }
  } else {
    const rootType = convertForeignJsonSchema(jsonSchema, '$', ic);
    const rootName = options?.rootType ?? '__Root';
    const rootAnns: IrAnnotation[] = [];
    if (typeof jsonSchema.description === 'string') {
      rootAnns.push({
        name: 'doc',
        args: [{ e: 'lit', value: { k: 'string', v: jsonSchema.description } }],
      });
    }
    if (jsonSchema.deprecated === true) rootAnns.push({ name: 'deprecated', args: [] });
    decls.push({
      d: 'type',
      name: rootName,
      type: rootType,
      ...(rootAnns.length ? { annotations: rootAnns } : {}),
      exported: true,
    });
    rootTypeRef = { k: 'named', name: rootName, args: [] };
  }

  decls.push({
    d: 'input',
    name: '__value',
    type: rootTypeRef,
    exported: true,
  });

  const modId = options?.moduleId ?? '<json-schema>';
  const envelope: IrEnvelope = {
    ir_version: IR_VERSION,
    entry: modId,
    modules: [{ id: modId, declarations: decls }],
    extensions: [],
  };

  const sortedLosses = sortLosses(ic.losses);
  if (lossPolicy === 'strict' && sortedLosses.length > 0) {
    throw new SchemaLossError(sortedLosses);
  }

  const structDiags = validateIrEnvelope(envelope, modId);
  if (structDiags.length > 0) {
    throw new Error(`fromJsonSchema produced invalid IR: ${structDiags[0].message}`);
  }
  const compiled = compileModel(envelope);
  if (!compiled.ok || !compiled.model) {
    const firstDiag: CoreDiagnostic | undefined = compiled.diagnostics[0];
    throw new Error(`fromJsonSchema compilation failed: ${firstDiag?.message ?? 'error'}`);
  }

  return {
    model: compiled.model,
    losses: sortedLosses,
    fidelity: sortedLosses.length === 0 ? 'exact' : 'narrowed',
  };
}

export function exportHybridBundle(
  target: CompiledSchema<any, any> | CompiledModel | TSchema<any, any, any>,
  options?: Omit<ToJsonSchemaOptions, 'lossPolicy'> & { lossPolicy?: 'report' | 'embed' },
): HybridBundle {
  let compiledModel: CompiledModel;
  if (target instanceof CompiledSchema) {
    compiledModel = target.model();
  } else if (target instanceof CompiledModel) {
    compiledModel = target;
  } else {
    compiledModel = TypeCompiler.compile(target).model();
  }
  const res = toJsonSchema(target, { ...options, lossPolicy: options?.lossPolicy ?? 'embed' });
  return {
    ir: compiledModel.envelope,
    jsonSchema: res.schema,
    losses: res.losses,
    fidelity: res.fidelity,
  };
}
