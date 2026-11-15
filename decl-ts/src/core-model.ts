/**
 * Lossless programmatic model builders, `CoreValue` / `CoreInput` data types,
 * portable compiler, evaluator, validator, and structural inspector backed by `decl-ir/v1`.
 */
import { checkSemanticModule } from './checker.ts';
import type { ConstraintTraceEntry } from './engine.ts';
import {
  IR_VERSION,
  canonicalFloat,
  diagToCoreDiagnostic,
  irToDecls,
  makeCoreDiagnostic,
  validateIrEnvelope,
} from './ir.ts';
import type {
  CoreDiagnostic,
  IrAnnotation,
  IrArrItem,
  IrBound,
  IrDecl,
  IrElseTail,
  IrEnvelope,
  IrExpr,
  IrForClause,
  IrImportItem,
  IrMatchArm,
  IrMember,
  IrModule,
  IrObjEntry,
  IrOrigin,
  IrScalar,
  IrSeverity,
  IrTemplatePart,
  IrType,
} from './ir.ts';
export type { CoreDiagnostic };
import { linkModules, runUniverse } from './module.ts';
import type { Module, ModuleUnit } from './module.ts';
import { Programs } from './qengine/programs.ts';
import {
  ABSENT,
  isArr,
  isMap,
  isRec,
  isRef,
  parsePath,
  pathStr,
  readJson,
  segText,
  sortDiags,
} from './semantics.ts';
import type { Diag, RecInst, Seg, Value } from './semantics.ts';

// ---------------- lossless values and inputs ----------------

/** Tagged lossless runtime value across TypeScript, Rust, and Python (`6.0` vs `6`, arbitrary ints). */
export type CoreValue =
  | { k: 'null' }
  | { k: 'bool'; v: boolean }
  | { k: 'int'; v: bigint }
  | { k: 'float'; v: number }
  | { k: 'string'; v: string }
  | { k: 'array'; items: CoreValue[] }
  | { k: 'object'; entries: [string, CoreValue][] };

/** Input binding source: canonical JSON text (via `readJson`) or lossless `CoreValue`. */
export type CoreInput = { kind: 'json'; text: string } | { kind: 'value'; value: CoreValue };

/** Convenience constructors for lossless `CoreValue` values. */
export const cv = {
  null: (): CoreValue => ({ k: 'null' }),
  bool: (v: boolean): CoreValue => ({ k: 'bool', v }),
  int: (v: bigint | number | string): CoreValue => ({
    k: 'int',
    v: typeof v === 'bigint' ? v : BigInt(v),
  }),
  float: (v: number): CoreValue => {
    if (!Number.isFinite(v)) throw new Error('non-finite CoreValue float');
    return { k: 'float', v: Object.is(v, -0) ? 0 : v };
  },
  str: (v: string): CoreValue => ({ k: 'string', v }),
  arr: (items: CoreValue[]): CoreValue => ({ k: 'array', items }),
  obj: (entries: [string, CoreValue][] | Record<string, CoreValue>): CoreValue => ({
    k: 'object',
    entries: Array.isArray(entries) ? entries : Object.entries(entries),
  }),
};

/** Serialize a `CoreValue` directly into canonical single-line UTF-8 JSON without `JSON.stringify`. */
export function coreValueToJson(val: CoreValue): string {
  switch (val.k) {
    case 'null':
      return 'null';
    case 'bool':
      return val.v ? 'true' : 'false';
    case 'int':
      return val.v.toString();
    case 'float':
      return canonicalFloat(val.v);
    case 'string':
      return JSON.stringify(val.v);
    case 'array':
      return `[${val.items.map(coreValueToJson).join(',')}]`;
    case 'object':
      return `{${val.entries.map(([k, v]) => `${JSON.stringify(k)}:${coreValueToJson(v)}`).join(',')}}`;
  }
}

function rawToCoreValue(raw: unknown): CoreValue {
  if (raw === null) return { k: 'null' };
  if (typeof raw === 'boolean') return { k: 'bool', v: raw };
  if (typeof raw === 'bigint') return { k: 'int', v: raw };
  if (typeof raw === 'number') {
    if (!Number.isFinite(raw)) throw new Error('non-finite JSON number');
    return { k: 'float', v: Object.is(raw, -0) ? 0 : raw };
  }
  if (typeof raw === 'string') return { k: 'string', v: raw };
  if (Array.isArray(raw)) return { k: 'array', items: raw.map(rawToCoreValue) };
  if (raw && typeof raw === 'object' && (raw as any).__jobj) {
    return {
      k: 'object',
      entries: ((raw as any).entries as [string, unknown][]).map(([k, v]) => [
        k,
        rawToCoreValue(v),
      ]),
    };
  }
  if (raw && typeof raw === 'object') {
    return {
      k: 'object',
      entries: Object.entries(raw).map(([k, v]) => [k, rawToCoreValue(v)]),
    };
  }
  throw new Error(`unexpected raw value: ${typeof raw}`);
}

/** Decode JSON text losslessly into `CoreValue`, preserving integers vs floats and object key order. */
export function jsonToCoreValue(jsonText: string): CoreValue {
  JSON.parse(jsonText);
  return rawToCoreValue(readJson(jsonText));
}

function coreValueToRaw(val: CoreValue): unknown {
  switch (val.k) {
    case 'null':
      return null;
    case 'bool':
      return val.v;
    case 'int':
      return val.v;
    case 'float':
      if (!Number.isFinite(val.v)) throw new Error('non-finite CoreValue float');
      return Object.is(val.v, -0) ? 0 : val.v;
    case 'string':
      return val.v;
    case 'array':
      return val.items.map(coreValueToRaw);
    case 'object':
      return {
        __jobj: true,
        entries: val.entries.map(([k, v]) => [k, coreValueToRaw(v)]),
      };
  }
}

// ---------------- low-level IR builders ----------------

function toBound(v: IrBound | bigint | number | string): IrBound {
  if (typeof v === 'object' && v !== null) return v;
  if (typeof v === 'string') return { k: 'const', name: v };
  if (typeof v === 'bigint') return { k: 'int', v: v.toString() };
  if (Number.isInteger(v)) return { k: 'int', v: String(v) };
  return { k: 'float', v: canonicalFloat(v) };
}

function toScalar(v: IrScalar | bigint | number | boolean | string | null): IrScalar {
  if (v === null) return { k: 'null' };
  if (typeof v === 'boolean') return { k: 'bool', v };
  if (typeof v === 'bigint') return { k: 'int', v: v.toString() };
  if (typeof v === 'number') return { k: 'float', v: canonicalFloat(v) };
  if (typeof v === 'string') return { k: 'string', v };
  return v;
}

function toTemplateParts(parts: (string | IrExpr | IrTemplatePart)[]): IrTemplatePart[] {
  return parts.map((p) => {
    if (typeof p === 'string') return { k: 'text', v: p };
    if ('k' in p) return p;
    return { k: 'expr', expr: p };
  });
}

/** 1:1 `IrType` constructors. */
export const t = {
  prim: (name: 'int' | 'uint' | 'float' | 'bool' | 'string' | 'null'): IrType => ({
    k: 'prim',
    name,
  }),
  int: (): IrType => ({ k: 'prim', name: 'int' }),
  uint: (): IrType => ({ k: 'prim', name: 'uint' }),
  float: (): IrType => ({ k: 'prim', name: 'float' }),
  bool: (): IrType => ({ k: 'prim', name: 'bool' }),
  string: (): IrType => ({ k: 'prim', name: 'string' }),
  nullType: (): IrType => ({ k: 'prim', name: 'null' }),
  bInt: (v: bigint | number | string): IrBound => ({ k: 'int', v: BigInt(v).toString() }),
  bFloat: (v: number): IrBound => ({ k: 'float', v: canonicalFloat(v) }),
  bConst: (name: string): IrBound => ({ k: 'const', name }),
  lit: (value: IrScalar | bigint | number | boolean | string | null): IrType => ({
    k: 'lit',
    value: toScalar(value),
  }),
  range: (
    lo: IrBound | bigint | number | string,
    hi: IrBound | bigint | number | string,
    opts?: { excl?: boolean },
  ): IrType => ({
    k: 'range',
    lo: toBound(lo),
    hi: toBound(hi),
    excl: Boolean(opts?.excl),
  }),
  pattern: (re: string): IrType => ({ k: 'pattern', re }),
  record: (members: IrMember[], opts?: { open?: boolean }): IrType => ({
    k: 'record',
    members,
    open: Boolean(opts?.open),
  }),
  map: (key: IrType, val: IrType): IrType => ({ k: 'map', key, val }),
  array: (
    elem: IrType,
    opts?: {
      lo?: IrBound | bigint | number | string;
      hi?: IrBound | bigint | number | string;
      excl?: boolean;
    },
  ): IrType => {
    const out: IrType = { k: 'array', elem };
    if (opts?.lo !== undefined) out.lo = toBound(opts.lo);
    if (opts?.hi !== undefined) out.hi = toBound(opts.hi);
    if (opts?.excl) out.excl = true;
    return out;
  },
  union: (arms: IrType[]): IrType => ({ k: 'union', arms }),
  nullable: (base: IrType): IrType => ({ k: 'union', arms: [base, { k: 'prim', name: 'null' }] }),
  isect: (arms: IrType[]): IrType => ({ k: 'isect', arms }),
  func: (params: IrType[], ret: IrType): IrType => ({ k: 'func', params, ret }),
  named: (name: string, opts?: { args?: IrType[]; preds?: IrExpr[]; ext?: IrType }): IrType => {
    const out: IrType = { k: 'named', name, args: opts?.args ?? [] };
    if (opts?.preds?.length) out.preds = opts.preds;
    if (opts?.ext) out.ext = opts.ext;
    return out;
  },
  ref: (target: IrType): IrType => ({ k: 'named', name: 'ref', args: [target] }),
  quantity: (dim: string): IrType => ({
    k: 'named',
    name: 'quantity',
    args: [{ k: 'named', name: dim, args: [] }],
  }),
};

/** 1:1 `IrMember`, `IrElseTail`, and `IrAnnotation` constructors. */
export const m = {
  required: (
    name: string,
    type: IrType,
    opts?: { annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'required',
    name,
    type,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  optional: (
    name: string,
    type: IrType,
    opts?: { annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'optional',
    name,
    type,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  defaulted: (
    name: string,
    type: IrType,
    expr: IrExpr,
    opts?: { annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'defaulted',
    name,
    type,
    expr,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  derived: (
    name: string,
    expr: IrExpr,
    opts?: { type?: IrType; annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'derived',
    name,
    ...(opts?.type ? { type: opts.type } : {}),
    expr,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  hidden: (
    name: string,
    expr: IrExpr,
    opts?: { type?: IrType; annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'hidden',
    name,
    ...(opts?.type ? { type: opts.type } : {}),
    expr,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  context: (
    variable: '$parent' | '$root' | '$key',
    type: IrType,
    opts?: { annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'context',
    variable,
    type,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  assert: (
    name: string,
    cond: IrExpr,
    opts?: { tail?: IrElseTail; annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'assert',
    name,
    cond,
    ...(opts?.tail ? { tail: opts.tail } : {}),
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  when: (
    cond: IrExpr,
    body: IrMember[],
    opts?: { annotations?: IrAnnotation[]; origin?: IrOrigin },
  ): IrMember => ({
    m: 'when',
    cond,
    body,
    ...(opts?.annotations?.length ? { annotations: opts.annotations } : {}),
    ...(opts?.origin ? { origin: opts.origin } : {}),
  }),
  inline: (severity: IrSeverity, template: (string | IrExpr | IrTemplatePart)[]): IrElseTail => ({
    t: 'inline',
    severity,
    template: toTemplateParts(template),
  }),
  refTail: (name: string, args: IrExpr[] = []): IrElseTail => ({ t: 'ref', name, args }),
  ann: (name: string, args: IrExpr[] = [], origin?: IrOrigin): IrAnnotation => ({
    name,
    args,
    ...(origin ? { origin } : {}),
  }),
};

/** 1:1 `IrExpr` constructors (syntax-free, no `paren` node). */
export const e = {
  null: (): IrExpr => ({ e: 'lit', value: { k: 'null' } }),
  bool: (v: boolean): IrExpr => ({ e: 'lit', value: { k: 'bool', v } }),
  int: (v: bigint | number | string): IrExpr => ({
    e: 'lit',
    value: { k: 'int', v: BigInt(v).toString() },
  }),
  float: (v: number): IrExpr => ({
    e: 'lit',
    value: { k: 'float', v: canonicalFloat(v) },
  }),
  str: (v: string): IrExpr => ({ e: 'lit', value: { k: 'string', v } }),
  quantity: (num: number | string, unit: string): IrExpr => ({
    e: 'quantity',
    num: typeof num === 'string' ? num : canonicalFloat(num),
    unit,
  }),
  template: (parts: (string | IrExpr | IrTemplatePart)[]): IrExpr => ({
    e: 'template',
    parts: toTemplateParts(parts),
  }),
  name: (name: string): IrExpr => ({ e: 'name', name }),
  ctx: (name: '$this' | '$parent' | '$root' | '$key' | '$path'): IrExpr => ({ e: 'ctx', name }),
  referrers: (type: string, member: string): IrExpr => ({ e: 'referrers', type, member }),
  kv: (key: string, val: IrExpr): IrObjEntry => ({ kind: 'kv', key, val }),
  objSpread: (expr: IrExpr): IrObjEntry => ({ kind: 'spread', expr }),
  obj: (entries: IrObjEntry[] | Record<string, IrExpr>): IrExpr => ({
    e: 'obj',
    entries: Array.isArray(entries)
      ? entries
      : Object.entries(entries).map(([key, val]) => ({ kind: 'kv' as const, key, val })),
  }),
  arrItem: (expr: IrExpr, spread = false): IrArrItem => ({ spread, expr }),
  arr: (items: (IrExpr | IrArrItem)[]): IrExpr => ({
    e: 'arr',
    items: items.map((it) => ('spread' in it && 'expr' in it ? it : { spread: false, expr: it })),
  }),
  clause: (v: string, iter: IrExpr, filters: IrExpr[] = []): IrForClause => ({ v, iter, filters }),
  comp: (head: IrExpr, clauses: IrForClause[]): IrExpr => ({ e: 'comp', head, clauses }),
  mapcomp: (key: IrExpr, val: IrExpr, clauses: IrForClause[]): IrExpr => ({
    e: 'mapcomp',
    key,
    val,
    clauses,
  }),
  bin: (op: string, l: IrExpr, r: IrExpr): IrExpr => ({ e: 'bin', op, l, r }),
  un: (op: string, x: IrExpr): IrExpr => ({ e: 'un', op, x }),
  if: (c: IrExpr, tBranch: IrExpr, fBranch: IrExpr): IrExpr => ({
    e: 'if',
    c,
    t: tBranch,
    f: fBranch,
  }),
  lambda: (params: string[], body: IrExpr): IrExpr => ({ e: 'lambda', params, body }),
  call: (fn: IrExpr, args: IrExpr[]): IrExpr => ({ e: 'call', fn, args }),
  member: (x: IrExpr, name: string, opts?: { safe?: boolean }): IrExpr =>
    opts?.safe ? { e: 'member', x, name, safe: true } : { e: 'member', x, name },
  index: (x: IrExpr, i: IrExpr): IrExpr => ({ e: 'index', x, i }),
  with: (base: IrExpr, patch: IrExpr): IrExpr => ({ e: 'with', base, patch }),
  pattern: (re: string): IrExpr => ({ e: 'pattern', re }),
  arm: (v: string, body: IrExpr, type?: IrType): IrMatchArm => ({
    v,
    ...(type ? { type } : {}),
    body,
  }),
  match: (subject: IrExpr, arms: IrMatchArm[]): IrExpr => ({ e: 'match', subject, arms }),
};

type DeclMetaOpts = { exported?: boolean; annotations?: IrAnnotation[]; origin?: IrOrigin };
function withDeclMeta<T extends IrDecl>(decl: T, opts?: DeclMetaOpts): T {
  if (opts?.exported) decl.exported = true;
  if (opts?.annotations?.length) decl.annotations = opts.annotations;
  if (opts?.origin) decl.origin = opts.origin;
  return decl;
}

/** 1:1 `IrDecl` constructors. */
export const d = {
  type: (
    name: string,
    type: IrType,
    opts?: DeclMetaOpts & { params?: { name: string; type?: IrType }[]; tail?: IrElseTail },
  ): IrDecl =>
    withDeclMeta(
      {
        d: 'type',
        name,
        ...(opts?.params?.length ? { params: opts.params } : {}),
        type,
        ...(opts?.tail ? { tail: opts.tail } : {}),
      },
      opts,
    ),
  const: (name: string, expr: IrExpr, opts?: DeclMetaOpts & { type?: IrType }): IrDecl =>
    withDeclMeta({ d: 'const', name, ...(opts?.type ? { type: opts.type } : {}), expr }, opts),
  func: (
    name: string,
    params: { name: string; type: IrType }[],
    body: IrExpr,
    opts?: DeclMetaOpts & { ret?: IrType },
  ): IrDecl =>
    withDeclMeta({ d: 'func', name, params, ...(opts?.ret ? { ret: opts.ret } : {}), body }, opts),
  output: (name: string, type: IrType, expr: IrExpr, opts?: DeclMetaOpts): IrDecl =>
    withDeclMeta({ d: 'output', name, type, expr }, opts),
  input: (name: string, type: IrType, opts?: DeclMetaOpts & { fallback?: IrExpr }): IrDecl =>
    withDeclMeta(
      { d: 'input', name, type, ...(opts?.fallback ? { fallback: opts.fallback } : {}) },
      opts,
    ),
  diagnostic: (
    name: string,
    params: { name: string; type: IrType }[],
    severity: IrSeverity,
    template: (string | IrExpr | IrTemplatePart)[],
    opts?: DeclMetaOpts,
  ): IrDecl =>
    withDeclMeta(
      { d: 'diagnostic', name, params, severity, template: toTemplateParts(template) },
      opts,
    ),
  dimension: (
    name: string,
    opts?: DeclMetaOpts & { terms?: { name: string; exp: number }[] },
  ): IrDecl =>
    withDeclMeta(
      { d: 'dimension', name, ...(opts?.terms !== undefined ? { terms: opts.terms } : {}) },
      opts,
    ),
  unit: (
    name: string,
    opts?: DeclMetaOpts & { dim?: string; factor?: IrExpr; base?: string },
  ): IrDecl =>
    withDeclMeta(
      {
        d: 'unit',
        name,
        ...(opts?.dim !== undefined ? { dim: opts.dim } : {}),
        ...(opts?.factor !== undefined ? { factor: opts.factor } : {}),
        ...(opts?.base !== undefined ? { base: opts.base } : {}),
      },
      opts,
    ),
  importNames: (from: string, names: IrImportItem[], opts?: DeclMetaOpts): IrDecl =>
    withDeclMeta({ d: 'import', from, names }, opts),
  importNs: (from: string, ns: string, opts?: DeclMetaOpts): IrDecl =>
    withDeclMeta({ d: 'import', from, ns }, opts),
  reExport: (from: string, names: IrImportItem[], opts?: DeclMetaOpts): IrDecl =>
    withDeclMeta({ d: 're_export', from, names }, opts),
};

/** Imperative builder for constructing an `IrModule` without `.decl` syntax. */
export class ModelBuilder {
  private readonly decls: IrDecl[] = [];

  /** Add a `type` declaration. */
  type(
    name: string,
    type: IrType,
    opts?: DeclMetaOpts & { params?: { name: string; type?: IrType }[]; tail?: IrElseTail },
  ): this {
    this.decls.push(d.type(name, type, opts));
    return this;
  }

  /** Add a `const` declaration. */
  const(name: string, expr: IrExpr, opts?: DeclMetaOpts & { type?: IrType }): this {
    this.decls.push(d.const(name, expr, opts));
    return this;
  }

  /** Add a `func` declaration. */
  func(
    name: string,
    params: { name: string; type: IrType }[],
    body: IrExpr,
    opts?: DeclMetaOpts & { ret?: IrType },
  ): this {
    this.decls.push(d.func(name, params, body, opts));
    return this;
  }

  /** Add an `output` root declaration. */
  output(name: string, type: IrType, expr: IrExpr, opts?: DeclMetaOpts): this {
    this.decls.push(d.output(name, type, expr, opts));
    return this;
  }

  /** Add an `input` root declaration. */
  input(name: string, type: IrType, opts?: DeclMetaOpts & { fallback?: IrExpr }): this {
    this.decls.push(d.input(name, type, opts));
    return this;
  }

  /** Add a `diagnostic` template declaration. */
  diagnostic(
    name: string,
    params: { name: string; type: IrType }[],
    severity: IrSeverity,
    template: (string | IrExpr | IrTemplatePart)[],
    opts?: DeclMetaOpts,
  ): this {
    this.decls.push(d.diagnostic(name, params, severity, template, opts));
    return this;
  }

  /** Add a `dimension` declaration. */
  dimension(name: string, opts?: DeclMetaOpts & { terms?: { name: string; exp: number }[] }): this {
    this.decls.push(d.dimension(name, opts));
    return this;
  }

  /** Add a `unit` declaration. */
  unit(name: string, opts?: DeclMetaOpts & { dim?: string; factor?: IrExpr; base?: string }): this {
    this.decls.push(d.unit(name, opts));
    return this;
  }

  /** Add a named `import` declaration. */
  importNames(from: string, names: IrImportItem[], opts?: DeclMetaOpts): this {
    this.decls.push(d.importNames(from, names, opts));
    return this;
  }

  /** Add a namespace `import * as ns` declaration. */
  importNs(from: string, ns: string, opts?: DeclMetaOpts): this {
    this.decls.push(d.importNs(from, ns, opts));
    return this;
  }

  /** Add a `re_export` declaration. */
  reExport(from: string, names: IrImportItem[], opts?: DeclMetaOpts): this {
    this.decls.push(d.reExport(from, names, opts));
    return this;
  }

  readonly required = m.required;
  readonly optional = m.optional;
  readonly defaulted = m.defaulted;
  readonly derived = m.derived;
  readonly hidden = m.hidden;
  readonly context = m.context;
  readonly assert = m.assert;
  readonly when = m.when;

  /** Materialize the accumulated declarations into an `IrModule`. */
  buildModule(id: string, origin?: IrOrigin): IrModule {
    return origin
      ? { id, declarations: [...this.decls], origin }
      : { id, declarations: [...this.decls] };
  }
}

/** Construct a single-module `IrEnvelope` using `ModelBuilder`. */
export function defineModel(
  id: string,
  build: (mb: ModelBuilder) => void,
  opts?: { origin?: IrOrigin; extensions?: string[] },
): IrEnvelope {
  const mb = new ModelBuilder();
  build(mb);
  return {
    ir_version: IR_VERSION,
    entry: id,
    modules: [mb.buildModule(id, opts?.origin)],
    extensions: [...(opts?.extensions ?? [])],
  };
}

/** Compose multiple `IrModule` entries into a multi-module `IrEnvelope`. */
export function defineUniverse(
  entry: string,
  modules: IrModule[],
  opts?: { extensions?: string[] },
): IrEnvelope {
  return {
    ir_version: IR_VERSION,
    entry,
    modules: [...modules],
    extensions: [...(opts?.extensions ?? [])],
  };
}

// ---------------- compilation, execution, validation, inspection ----------------

export type CompileOptions = {
  allowExtensions?: string[];
};

export type CompileResult = {
  ok: boolean;
  model?: CompiledModel;
  diagnostics: CoreDiagnostic[];
  portable: boolean;
};

export type ValidateResult = {
  ok: boolean;
  diagnostics: CoreDiagnostic[];
  portable: boolean;
};

export type EvaluateOptions = {
  inputs?: Record<string, CoreInput>;
  outputs?: string[];
};

export type EvaluateResult = {
  ok: boolean;
  outputsJson: Record<string, string>;
  outputsValue: Record<string, CoreValue>;
  diagnostics: CoreDiagnostic[];
  portable: boolean;
};

/** Deterministic structural summary returned by `CompiledModel.inspect()`. */
export type ModelSummary = {
  ir_version: string;
  entry: string;
  portable: boolean;
  modules: {
    id: string;
    types: {
      name: string;
      exported: boolean;
      params: string[];
      kind: string;
      open: boolean;
      members: { name: string; kind: string; has_type: boolean }[];
      refs: { member: string; target: string }[];
      referrers: { in_member: string; source_type: string; source_member: string }[];
      constraints: { name: string; severity: string }[];
    }[];
    inputs: { name: string; exported: boolean; has_fallback: boolean }[];
    outputs: { name: string; exported: boolean }[];
    diagnostics: { name: string; severity: string; exported: boolean }[];
  }[];
};

/** Unified Stage 2 diagnostic issue returned by schema validators and runtime traces. */
export type SchemaIssue = {
  code?: string;
  id?: string;
  severity: IrSeverity;
  message: string;
  path: (string | number)[];
  decl_path: string;
};

/** Edge category in the static schema-level dependency graph. */
export type DependencyEdgeKind =
  | 'type'
  | 'bound'
  | 'member'
  | 'ref'
  | 'referrers'
  | 'when'
  | 'diagnostic'
  | 'context'
  | 'const'
  | 'func'
  | 'root';

export type StaticDependencyNode = {
  id: string;
  module: string;
  kind:
    | 'type'
    | 'member'
    | 'assert'
    | 'diagnostic'
    | 'dimension'
    | 'unit'
    | 'const'
    | 'func'
    | 'input'
    | 'output';
  memberKind?: 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden';
  severity?: IrSeverity;
};

export type StaticDependencyEdge = {
  from: string;
  to: string;
  via: DependencyEdgeKind;
};

export type StaticDependencyGraph = {
  nodes: StaticDependencyNode[];
  edges: StaticDependencyEdge[];
  forward: Record<string, string[]>;
  reverse: Record<string, string[]>;
  forwardTransitive: Record<string, string[]>;
  reverseTransitive: Record<string, string[]>;
};

export type DependencyQueryOptions = {
  transitive?: boolean;
};

export type StripRootSpec = {
  typeName?: string;
  inputName?: string;
};

export type RuntimeInstanceNode = {
  path: string;
  type?: string;
  parent: string | null;
};

export type RuntimeRefEdge = {
  from: string;
  member: string;
  slotPath: string;
  to: string;
  targetType?: string;
};

export type RuntimeConstraintStatus = {
  id: string;
  instance: string;
  type?: string;
  name: string;
  severity: IrSeverity;
  status: 'passed' | 'failed' | 'skipped';
  reads: string[];
};

export type RuntimeDependencyTrace<Out = unknown> = {
  ok: boolean;
  value?: Out;
  outputsJson?: Record<string, string>;
  outputsValue?: Record<string, CoreValue>;
  issues: SchemaIssue[];
  instances: RuntimeInstanceNode[];
  instancesByType: Record<string, string[]>;
  refs: RuntimeRefEdge[];
  outboundRefs: Record<string, RuntimeRefEdge[]>;
  inboundRefs: Record<string, RuntimeRefEdge[]>;
  constraints: RuntimeConstraintStatus[];
  forward: Record<string, string[]>;
  reverse: Record<string, string[]>;
  forwardTransitive: Record<string, string[]>;
  reverseTransitive: Record<string, string[]>;
};

type CompiledUnitMeta = {
  id: string;
  defaultSource: string;
  declSources: Map<object, string>;
  unit: ModuleUnit;
};

function typeNameSummary(ty: IrType): string {
  switch (ty.k) {
    case 'named':
      return ty.args.length ? `${ty.name}<${ty.args.map(typeNameSummary).join(',')}>` : ty.name;
    case 'array':
      return `${typeNameSummary(ty.elem)}[]`;
    case 'map':
      return `{[${typeNameSummary(ty.key)}]:${typeNameSummary(ty.val)}}`;
    case 'prim':
      return ty.name;
    case 'pattern':
      return 'pattern';
    case 'range':
      return 'range';
    case 'record':
      return 'record';
    case 'union':
      return ty.arms.map(typeNameSummary).join('|');
    case 'isect':
      return ty.arms.map(typeNameSummary).join('&');
    case 'func':
      return 'func';
    case 'lit':
      return 'lit';
  }
}

function collectRefsInType(ty: IrType | undefined, out: string[]): void {
  if (!ty) return;
  switch (ty.k) {
    case 'named':
      if (ty.name === 'ref' && ty.args.length > 0) {
        out.push(typeNameSummary(ty.args[0]));
      }
      for (const a of ty.args) collectRefsInType(a, out);
      if (ty.ext) collectRefsInType(ty.ext, out);
      break;
    case 'array':
      collectRefsInType(ty.elem, out);
      break;
    case 'map':
      collectRefsInType(ty.key, out);
      collectRefsInType(ty.val, out);
      break;
    case 'union':
    case 'isect':
      for (const a of ty.arms) collectRefsInType(a, out);
      break;
    case 'func':
      for (const p of ty.params) collectRefsInType(p, out);
      collectRefsInType(ty.ret, out);
      break;
    case 'record':
      for (const mem of ty.members) {
        if ('type' in mem && mem.type) collectRefsInType(mem.type, out);
      }
      break;
  }
}

function collectReferrersInExpr(
  expr: IrExpr | undefined,
  out: { source_type: string; source_member: string }[],
): void {
  if (!expr) return;
  switch (expr.e) {
    case 'referrers':
      out.push({ source_type: expr.type, source_member: expr.member });
      break;
    case 'template':
      for (const p of expr.parts) if (p.k === 'expr') collectReferrersInExpr(p.expr, out);
      break;
    case 'obj':
      for (const en of expr.entries) {
        if (en.kind === 'kv') collectReferrersInExpr(en.val, out);
        else collectReferrersInExpr(en.expr, out);
      }
      break;
    case 'arr':
      for (const it of expr.items) collectReferrersInExpr(it.expr, out);
      break;
    case 'comp':
      collectReferrersInExpr(expr.head, out);
      for (const c of expr.clauses) {
        collectReferrersInExpr(c.iter, out);
        for (const f of c.filters) collectReferrersInExpr(f, out);
      }
      break;
    case 'mapcomp':
      collectReferrersInExpr(expr.key, out);
      collectReferrersInExpr(expr.val, out);
      for (const c of expr.clauses) {
        collectReferrersInExpr(c.iter, out);
        for (const f of c.filters) collectReferrersInExpr(f, out);
      }
      break;
    case 'bin':
      collectReferrersInExpr(expr.l, out);
      collectReferrersInExpr(expr.r, out);
      break;
    case 'un':
      collectReferrersInExpr(expr.x, out);
      break;
    case 'if':
      collectReferrersInExpr(expr.c, out);
      collectReferrersInExpr(expr.t, out);
      collectReferrersInExpr(expr.f, out);
      break;
    case 'lambda':
      collectReferrersInExpr(expr.body, out);
      break;
    case 'call':
      collectReferrersInExpr(expr.fn, out);
      for (const a of expr.args) collectReferrersInExpr(a, out);
      break;
    case 'member':
      collectReferrersInExpr(expr.x, out);
      break;
    case 'index':
      collectReferrersInExpr(expr.x, out);
      collectReferrersInExpr(expr.i, out);
      break;
    case 'with':
      collectReferrersInExpr(expr.base, out);
      collectReferrersInExpr(expr.patch, out);
      break;
    case 'match':
      collectReferrersInExpr(expr.subject, out);
      for (const a of expr.arms) collectReferrersInExpr(a.body, out);
      break;
  }
}

function summarizeRecord(
  membersList: IrMember[],
  diagSev: Map<string, IrSeverity>,
  out: {
    members: { name: string; kind: string; has_type: boolean }[];
    refs: { member: string; target: string }[];
    referrers: { in_member: string; source_type: string; source_member: string }[];
    constraints: { name: string; severity: string }[];
  },
): void {
  for (const mem of membersList) {
    if (
      mem.m === 'required' ||
      mem.m === 'optional' ||
      mem.m === 'defaulted' ||
      mem.m === 'derived' ||
      mem.m === 'hidden'
    ) {
      out.members.push({ name: mem.name, kind: mem.m, has_type: Boolean(mem.type) });
      if (mem.type) {
        const targets: string[] = [];
        collectRefsInType(mem.type, targets);
        for (const tgt of targets) out.refs.push({ member: mem.name, target: tgt });
      }
      if (mem.m === 'defaulted' || mem.m === 'derived' || mem.m === 'hidden') {
        const rq: { source_type: string; source_member: string }[] = [];
        collectReferrersInExpr(mem.expr, rq);
        for (const q of rq) {
          out.referrers.push({
            in_member: mem.name,
            source_type: q.source_type,
            source_member: q.source_member,
          });
        }
      }
    } else if (mem.m === 'assert') {
      let sev = 'error';
      if (mem.tail?.t === 'inline') sev = mem.tail.severity;
      else if (mem.tail?.t === 'ref') sev = diagSev.get(mem.tail.name) ?? 'error';
      out.constraints.push({ name: mem.name, severity: sev });
    } else if (mem.m === 'when') {
      summarizeRecord(mem.body, diagSev, out);
    }
  }
}

function buildSummary(envelope: IrEnvelope, portable: boolean): ModelSummary {
  const diagSev = new Map<string, IrSeverity>();
  for (const mod of envelope.modules) {
    for (const decl of mod.declarations) {
      if (decl.d === 'diagnostic') diagSev.set(decl.name, decl.severity);
    }
  }
  return {
    ir_version: envelope.ir_version,
    entry: envelope.entry,
    portable,
    modules: envelope.modules.map((mod) => {
      const types: ModelSummary['modules'][number]['types'] = [];
      const inputs: ModelSummary['modules'][number]['inputs'] = [];
      const outputs: ModelSummary['modules'][number]['outputs'] = [];
      const diagnostics: ModelSummary['modules'][number]['diagnostics'] = [];
      for (const decl of mod.declarations) {
        if (decl.d === 'type') {
          const info = {
            members: [] as { name: string; kind: string; has_type: boolean }[],
            refs: [] as { member: string; target: string }[],
            referrers: [] as { in_member: string; source_type: string; source_member: string }[],
            constraints: [] as { name: string; severity: string }[],
          };
          const rec =
            decl.type.k === 'record'
              ? decl.type
              : decl.type.k === 'named' && decl.type.ext?.k === 'record'
                ? decl.type.ext
                : undefined;
          if (rec) summarizeRecord(rec.members, diagSev, info);
          if (decl.tail) {
            const sev =
              decl.tail.t === 'inline'
                ? decl.tail.severity
                : (diagSev.get(decl.tail.name) ?? 'error');
            info.constraints.push({ name: decl.name, severity: sev });
          }
          types.push({
            name: decl.name,
            exported: Boolean(decl.exported),
            params: (decl.params ?? []).map((p) => p.name),
            kind: decl.type.k,
            open: rec ? rec.open : false,
            members: info.members,
            refs: info.refs,
            referrers: info.referrers,
            constraints: info.constraints,
          });
        } else if (decl.d === 'input') {
          inputs.push({
            name: decl.name,
            exported: Boolean(decl.exported),
            has_fallback: Boolean(decl.fallback),
          });
        } else if (decl.d === 'output') {
          outputs.push({ name: decl.name, exported: Boolean(decl.exported) });
        } else if (decl.d === 'diagnostic') {
          diagnostics.push({
            name: decl.name,
            severity: decl.severity,
            exported: Boolean(decl.exported),
          });
        }
      }
      return { id: mod.id, types, inputs, outputs, diagnostics };
    }),
  };
}

function cmpLex(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/** Normalize an engine/diagnostic path string (optionally stripping a standalone `__value` root to `$`). */
export function normalizeTracePath(rawPath: string, stripRoot?: string): string {
  if (!rawPath) return '';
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

/** Extract path segments from a raw path string (optionally stripping a standalone `__value` root). */
export function normalizePathSegments(rawPath: string, stripRoot?: string): (string | number)[] {
  if (!rawPath) return [];
  try {
    const segs = parsePath(rawPath, '$');
    const tail =
      (stripRoot && segs.length > 0 && segText(segs[0]) === stripRoot) || rawPath[0] === '$'
        ? segs.slice(1)
        : segs;
    return tail.map((s) => segText(s));
  } catch {
    return [rawPath];
  }
}

/** Convert a `CoreDiagnostic` into a normalized Stage 2 `SchemaIssue`. */
export function coreDiagToSchemaIssue(diag: CoreDiagnostic, stripRoot?: string): SchemaIssue {
  const declPath = normalizeTracePath(diag.path, stripRoot);
  const issue: SchemaIssue = {
    ...(diag.code !== undefined ? { code: diag.code } : {}),
    ...(diag.id !== undefined ? { id: diag.id } : {}),
    severity: diag.severity,
    message: diag.message,
    path: normalizePathSegments(diag.path, stripRoot),
    decl_path: declPath,
  };
  return issue;
}

type StaticShape =
  | { k: 'rec'; name: string }
  | { k: 'ref'; target: StaticShape }
  | { k: 'arr'; elem: StaticShape }
  | { k: 'map'; val: StaticShape }
  | { k: 'union'; arms: StaticShape[] }
  | { k: 'unknown' };

function elemShapeOf(shape: StaticShape): StaticShape {
  switch (shape.k) {
    case 'arr':
      return shape.elem;
    case 'map':
      return shape.val;
    case 'ref':
      return elemShapeOf(shape.target);
    case 'union': {
      const arms = shape.arms.map(elemShapeOf).filter((s) => s.k !== 'unknown');
      return arms.length === 1
        ? arms[0]
        : arms.length > 1
          ? { k: 'union', arms }
          : { k: 'unknown' };
    }
    default:
      return { k: 'unknown' };
  }
}

function arrElemShape(shape: StaticShape): StaticShape {
  if (shape.k === 'arr') return shape.elem;
  if (shape.k === 'map') return shape.val;
  if (shape.k === 'ref') return arrElemShape(shape.target);
  if (shape.k === 'union') {
    const arms = shape.arms.map(arrElemShape).filter((s) => s.k !== 'unknown');
    return arms.length === 1 ? arms[0] : arms.length > 1 ? { k: 'union', arms } : { k: 'unknown' };
  }
  return { k: 'unknown' };
}

function computeTransitiveMap(
  keys: string[],
  direct: Record<string, string[]>,
): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  for (const start of keys) {
    const visited = new Set<string>();
    const stack = [...(direct[start] ?? [])];
    while (stack.length > 0) {
      const cur = stack.pop()!;
      if (cur === start || visited.has(cur)) continue;
      visited.add(cur);
      for (const next of direct[cur] ?? []) {
        if (!visited.has(next)) stack.push(next);
      }
    }
    out[start] = [...visited].sort(cmpLex);
  }
  return out;
}

const HIGHER_ORDER_ARRAY_METHODS = new Set([
  'map',
  'flatMap',
  'filter',
  'all',
  'any',
  'sortBy',
  'countBy',
  'uniqueBy',
  'partition',
  'find',
  'first',
  'fold',
  'reduce',
]);

function stdCallPath(fn: IrExpr): string[] | null {
  if (fn.e === 'name' && fn.name === 'std') return ['std'];
  if (fn.e === 'member' && !fn.safe) {
    const base = stdCallPath(fn.x);
    if (base) return [...base, fn.name];
  }
  return null;
}

function buildStaticDependencyGraph(
  envelope: IrEnvelope,
  linkedModules: Module[],
  stripRoot?: StripRootSpec,
): StaticDependencyGraph {
  const nodesMap = new Map<string, StaticDependencyNode>();
  const edgeMap = new Map<string, StaticDependencyEdge>();
  const addNode = (node: StaticDependencyNode) => {
    if (!nodesMap.has(node.id)) nodesMap.set(node.id, node);
  };
  const addEdge = (from: string, to: string, via: DependencyEdgeKind) => {
    if (!from || !to || from === to) return;
    const key = `${from}\0${to}\0${via}`;
    if (!edgeMap.has(key)) edgeMap.set(key, { from, to, via });
  };

  const modEnvById = new Map<string, Module>();
  for (const lm of linkedModules) modEnvById.set(lm.path, lm);

  const diagSev = new Map<string, IrSeverity>();
  const dimDecls = new Map<string, string>(); // dim name -> mod.id
  const unitDecls = new Map<string, string>(); // unit name -> mod.id
  const typeDeclsGlobal = new Map<
    string,
    { mod: IrModule; decl: Extract<IrDecl, { d: 'type' }> }
  >();
  const funcDeclsGlobal = new Map<string, Extract<IrDecl, { d: 'func' }>>();
  const constDeclsGlobal = new Map<string, Extract<IrDecl, { d: 'const' }>>();
  const diagDeclsGlobal = new Map<string, Extract<IrDecl, { d: 'diagnostic' }>>();
  const singleRoots: string[] = [];

  const renameType = (name: string): string =>
    stripRoot?.typeName && name === stripRoot.typeName ? '$root' : name;
  const typeNodeId = (name: string): string => `type:${renameType(name)}`;

  for (const mod of envelope.modules) {
    for (const decl of mod.declarations) {
      if (decl.d === 'diagnostic') {
        diagSev.set(decl.name, decl.severity);
        diagDeclsGlobal.set(decl.name, decl);
        addNode({
          id: `diagnostic:${decl.name}`,
          module: mod.id,
          kind: 'diagnostic',
          severity: decl.severity,
        });
      } else if (decl.d === 'dimension') {
        dimDecls.set(decl.name, mod.id);
        addNode({ id: `dimension:${decl.name}`, module: mod.id, kind: 'dimension' });
      } else if (decl.d === 'unit') {
        unitDecls.set(decl.name, mod.id);
        addNode({ id: `unit:${decl.name}`, module: mod.id, kind: 'unit' });
      } else if (decl.d === 'const') {
        constDeclsGlobal.set(decl.name, decl);
        addNode({ id: `const:${decl.name}`, module: mod.id, kind: 'const' });
      } else if (decl.d === 'func') {
        funcDeclsGlobal.set(decl.name, decl);
        addNode({ id: `func:${decl.name}`, module: mod.id, kind: 'func' });
      } else if (decl.d === 'input') {
        if (!stripRoot?.inputName || decl.name !== stripRoot.inputName) {
          const id = `input:${decl.name}`;
          addNode({ id, module: mod.id, kind: 'input' });
          singleRoots.push(id);
        }
      } else if (decl.d === 'output') {
        const id = `output:${decl.name}`;
        addNode({ id, module: mod.id, kind: 'output' });
        singleRoots.push(id);
      } else if (decl.d === 'type') {
        typeDeclsGlobal.set(decl.name, { mod, decl });
        addNode({ id: typeNodeId(decl.name), module: mod.id, kind: 'type' });
      }
    }
  }

  const getRecordMembersOfType = (
    ty: IrType,
    visited = new Set<string>(),
  ): Map<
    string,
    IrMember & { m: 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden' }
  > => {
    const out = new Map<
      string,
      IrMember & { m: 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden' }
    >();
    const collectList = (list: IrMember[]) => {
      for (const mem of list) {
        if (
          mem.m === 'required' ||
          mem.m === 'optional' ||
          mem.m === 'defaulted' ||
          mem.m === 'derived' ||
          mem.m === 'hidden'
        ) {
          out.set(mem.name, mem);
        } else if (mem.m === 'when') {
          collectList(mem.body);
        }
      }
    };
    if (ty.k === 'record') {
      collectList(ty.members);
    } else if (ty.k === 'named') {
      if (ty.ext?.k === 'record') {
        const baseDecl = !visited.has(ty.name) ? typeDeclsGlobal.get(ty.name) : undefined;
        if (baseDecl) {
          visited.add(ty.name);
          for (const [k, v] of getRecordMembersOfType(baseDecl.decl.type, visited)) out.set(k, v);
        }
        collectList(ty.ext.members);
      } else if (!visited.has(ty.name)) {
        const baseDecl = typeDeclsGlobal.get(ty.name);
        if (baseDecl) {
          visited.add(ty.name);
          return getRecordMembersOfType(baseDecl.decl.type, visited);
        }
      }
    }
    return out;
  };

  const shapeOfType = (ty: IrType | undefined, params = new Set<string>()): StaticShape => {
    if (!ty) return { k: 'unknown' };
    switch (ty.k) {
      case 'named': {
        if (params.has(ty.name)) return { k: 'unknown' };
        if (ty.name === 'ref' && ty.args.length === 1) {
          return { k: 'ref', target: shapeOfType(ty.args[0], params) };
        }
        if (ty.name === 'quantity') return { k: 'unknown' };
        if (ty.ext?.k === 'record') return { k: 'rec', name: ty.name };
        const td = typeDeclsGlobal.get(ty.name);
        if (!td) return { k: 'unknown' };
        if (td.decl.type.k === 'record' || (td.decl.type.k === 'named' && td.decl.type.ext)) {
          return { k: 'rec', name: ty.name };
        }
        const nextParams = new Set(params);
        for (const p of td.decl.params ?? []) nextParams.add(p.name);
        return shapeOfType(td.decl.type, nextParams);
      }
      case 'array':
        return { k: 'arr', elem: shapeOfType(ty.elem, params) };
      case 'map':
        return { k: 'map', val: shapeOfType(ty.val, params) };
      case 'union': {
        const arms = ty.arms.map((a) => shapeOfType(a, params)).filter((s) => s.k !== 'unknown');
        return arms.length === 1
          ? arms[0]
          : arms.length > 1
            ? { k: 'union', arms }
            : { k: 'unknown' };
      }
      case 'isect': {
        for (const a of ty.arms) {
          const s = shapeOfType(a, params);
          if (s.k !== 'unknown') return s;
        }
        return { k: 'unknown' };
      }
      default:
        return { k: 'unknown' };
    }
  };

  // Pre-build record member maps + parent record map for `$parent` context tracking
  const recMemberDecls = new Map<
    string,
    Map<string, IrMember & { m: 'required' | 'optional' | 'defaulted' | 'derived' | 'hidden' }>
  >();
  const parentRecs = new Map<string, Set<string>>();
  for (const [name, entry] of typeDeclsGlobal) {
    const membersMap = getRecordMembersOfType(entry.decl.type);
    if (
      membersMap.size > 0 ||
      entry.decl.type.k === 'record' ||
      (entry.decl.type.k === 'named' && entry.decl.type.ext?.k === 'record')
    ) {
      recMemberDecls.set(name, membersMap);
      for (const mem of membersMap.values()) {
        if (mem.type) {
          const s = shapeOfType(mem.type);
          const registerParent = (sh: StaticShape) => {
            if (sh.k === 'rec') {
              (parentRecs.get(sh.name) ?? parentRecs.set(sh.name, new Set()).get(sh.name)!).add(
                name,
              );
            } else if (sh.k === 'arr' || sh.k === 'map') {
              registerParent(sh.k === 'arr' ? sh.elem : sh.val);
            } else if (sh.k === 'union') {
              sh.arms.forEach(registerParent);
            }
          };
          registerParent(s);
        }
      }
    }
  }

  // Track where a member or type originates for inherited members
  const memberOwnerType = (recName: string, memberName: string): string => {
    const td = typeDeclsGlobal.get(recName);
    if (!td) return renameType(recName);
    const hasOwn = (list: IrMember[]): boolean =>
      list.some((mem) =>
        mem.m === 'when'
          ? hasOwn(mem.body)
          : 'name' in mem && (mem as { name: string }).name === memberName,
      );
    const ownList =
      td.decl.type.k === 'record'
        ? td.decl.type.members
        : td.decl.type.k === 'named' && td.decl.type.ext?.k === 'record'
          ? td.decl.type.ext.members
          : [];
    if (hasOwn(ownList)) return renameType(recName);
    if (td.decl.type.k === 'named' && td.decl.type.ext?.k === 'record') {
      return memberOwnerType(td.decl.type.name, memberName);
    }
    return renameType(recName);
  };

  type ScopeNames = {
    mod: IrModule;
    typeParams: Set<string>;
    recordType?: string;
    locals: Map<string, StaticShape>;
  };

  const ensureDimensionNode = (dim: string, fallbackMod: string) => {
    const id = `dimension:${dim}`;
    if (!nodesMap.has(id))
      addNode({ id, module: dimDecls.get(dim) ?? fallbackMod, kind: 'dimension' });
    return id;
  };
  const ensureUnitNode = (unit: string, fallbackMod: string) => {
    const id = `unit:${unit}`;
    if (!nodesMap.has(id))
      addNode({ id, module: unitDecls.get(unit) ?? fallbackMod, kind: 'unit' });
    return id;
  };

  const resolveConstBound = (bound: IrBound | undefined, fromId: string, mod: IrModule) => {
    if (bound?.k === 'const' && constDeclsGlobal.has(bound.name)) {
      addEdge(fromId, `const:${bound.name}`, 'bound');
    } else if (bound?.k === 'const' && modEnvById.get(mod.id)?.env.imports.has(bound.name)) {
      const imp = modEnvById.get(mod.id)!.env.imports.get(bound.name)!;
      if (constDeclsGlobal.has(imp.name)) addEdge(fromId, `const:${imp.name}`, 'bound');
    }
  };

  const memberShapeCache = new Map<string, StaticShape>();
  const memberShapeVisiting = new Set<string>();

  const walkTypeEdges = (
    ty: IrType | undefined,
    fromId: string,
    sc: ScopeNames,
    viaKind: DependencyEdgeKind = 'type',
  ) => {
    if (!ty) return;
    switch (ty.k) {
      case 'range':
        resolveConstBound(ty.lo, fromId, sc.mod);
        resolveConstBound(ty.hi, fromId, sc.mod);
        break;
      case 'array':
        resolveConstBound(ty.lo, fromId, sc.mod);
        resolveConstBound(ty.hi, fromId, sc.mod);
        walkTypeEdges(ty.elem, fromId, sc, viaKind);
        break;
      case 'map':
        walkTypeEdges(ty.key, fromId, sc, viaKind);
        walkTypeEdges(ty.val, fromId, sc, viaKind);
        break;
      case 'union':
      case 'isect':
        for (const a of ty.arms) walkTypeEdges(a, fromId, sc, viaKind);
        break;
      case 'func':
        for (const p of ty.params) walkTypeEdges(p, fromId, sc, viaKind);
        walkTypeEdges(ty.ret, fromId, sc, viaKind);
        break;
      case 'record':
        for (const mem of ty.members) {
          if (
            (mem.m === 'required' ||
              mem.m === 'optional' ||
              mem.m === 'defaulted' ||
              mem.m === 'derived' ||
              mem.m === 'hidden') &&
            mem.type
          ) {
            walkTypeEdges(mem.type, fromId, sc, viaKind);
          }
        }
        break;
      case 'named': {
        if (sc.typeParams.has(ty.name)) break;
        if (ty.name === 'ref') {
          for (const a of ty.args) walkTypeEdges(a, fromId, sc, 'ref');
        } else if (ty.name === 'quantity') {
          if (ty.args[0]?.k === 'named') {
            const dimId = ensureDimensionNode(ty.args[0].name, sc.mod.id);
            addEdge(fromId, dimId, 'bound');
          }
        } else {
          if (typeDeclsGlobal.has(ty.name)) {
            addEdge(fromId, typeNodeId(ty.name), viaKind);
          } else {
            const imp = modEnvById.get(sc.mod.id)?.env.imports.get(ty.name);
            if (imp && typeDeclsGlobal.has(imp.name))
              addEdge(fromId, typeNodeId(imp.name), viaKind);
          }
          for (const a of ty.args) walkTypeEdges(a, fromId, sc, viaKind);
        }
        for (const p of ty.preds ?? []) walkExpr(p, fromId, sc, 'member');
        if (ty.ext) walkTypeEdges(ty.ext, fromId, sc, viaKind);
        break;
      }
    }
  };

  const getMemberShape = (recName: string, memName: string, sc: ScopeNames): StaticShape => {
    const key = `${recName}.${memName}`;
    const hit = memberShapeCache.get(key);
    if (hit) return hit;
    const mem = recMemberDecls.get(recName)?.get(memName);
    if (!mem) return { k: 'unknown' };
    if (mem.type) {
      const sh = shapeOfType(mem.type, sc.typeParams);
      memberShapeCache.set(key, sh);
      return sh;
    }
    if ((mem.m === 'derived' || mem.m === 'hidden') && !memberShapeVisiting.has(key)) {
      memberShapeVisiting.add(key);
      try {
        const sh = inferExprShapeOnly(mem.expr, { ...sc, recordType: recName, locals: new Map() });
        memberShapeCache.set(key, sh);
        return sh;
      } finally {
        memberShapeVisiting.delete(key);
      }
    }
    return { k: 'unknown' };
  };

  const inferExprShapeOnly = (expr: IrExpr, sc: ScopeNames): StaticShape =>
    walkExpr(expr, '', sc, 'member');

  const emitMemberRead = (
    fromId: string,
    targetShape: StaticShape,
    memberName: string,
    sc: ScopeNames,
    throughRef: boolean,
    memberVia: DependencyEdgeKind,
  ): StaticShape => {
    const via: DependencyEdgeKind = memberVia === 'when' ? 'when' : throughRef ? 'ref' : memberVia;
    switch (targetShape.k) {
      case 'ref':
        return emitMemberRead(fromId, targetShape.target, memberName, sc, true, memberVia);
      case 'rec': {
        const owner = memberOwnerType(targetShape.name, memberName);
        if (recMemberDecls.get(targetShape.name)?.has(memberName)) {
          if (fromId) addEdge(fromId, `${owner}.${memberName}`, via);
          return getMemberShape(targetShape.name, memberName, sc);
        }
        return { k: 'unknown' };
      }
      case 'union': {
        const arms = targetShape.arms
          .map((a) => emitMemberRead(fromId, a, memberName, sc, throughRef, memberVia))
          .filter((s) => s.k !== 'unknown');
        return arms.length === 1
          ? arms[0]
          : arms.length > 1
            ? { k: 'union', arms }
            : { k: 'unknown' };
      }
      default:
        return { k: 'unknown' };
    }
  };

  const walkExpr = (
    expr: IrExpr,
    fromId: string,
    sc: ScopeNames,
    memberVia: DependencyEdgeKind,
  ): StaticShape => {
    switch (expr.e) {
      case 'lit':
      case 'pattern':
        return { k: 'unknown' };
      case 'quantity': {
        if (fromId && unitDecls.has(expr.unit))
          addEdge(fromId, ensureUnitNode(expr.unit, sc.mod.id), 'bound');
        return { k: 'unknown' };
      }
      case 'template': {
        for (const p of expr.parts) {
          if (p.k === 'expr') walkExpr(p.expr, fromId, sc, memberVia);
        }
        return { k: 'unknown' };
      }
      case 'name': {
        if (expr.name === 'std') return { k: 'unknown' };
        if (sc.locals.has(expr.name)) return sc.locals.get(expr.name)!;
        if (sc.recordType && recMemberDecls.get(sc.recordType)?.has(expr.name)) {
          const owner = memberOwnerType(sc.recordType, expr.name);
          if (fromId) addEdge(fromId, `${owner}.${expr.name}`, memberVia);
          return getMemberShape(sc.recordType, expr.name, sc);
        }
        const lm = modEnvById.get(sc.mod.id);
        const targetMod = lm?.env.imports.get(expr.name);
        const resolvedName = targetMod ? targetMod.name : expr.name;
        if (constDeclsGlobal.has(resolvedName)) {
          if (fromId)
            addEdge(fromId, `const:${resolvedName}`, memberVia === 'when' ? 'when' : 'const');
          const c = constDeclsGlobal.get(resolvedName)!;
          return c.type ? shapeOfType(c.type) : { k: 'unknown' };
        }
        if (funcDeclsGlobal.has(resolvedName)) {
          if (fromId)
            addEdge(fromId, `func:${resolvedName}`, memberVia === 'when' ? 'when' : 'func');
          const f = funcDeclsGlobal.get(resolvedName)!;
          return f.ret ? shapeOfType(f.ret) : { k: 'unknown' };
        }
        if (
          lm?.env.inputs.has(resolvedName) ||
          envelope.modules.some((m) =>
            m.declarations.some((d) => d.d === 'input' && d.name === resolvedName),
          )
        ) {
          if (fromId && (!stripRoot?.inputName || resolvedName !== stripRoot.inputName)) {
            addEdge(fromId, `input:${resolvedName}`, memberVia === 'when' ? 'when' : 'root');
          }
          for (const m of envelope.modules) {
            const inp = m.declarations.find((d) => d.d === 'input' && d.name === resolvedName);
            if (inp && inp.d === 'input') return shapeOfType(inp.type);
          }
        }
        for (const m of envelope.modules) {
          const outp = m.declarations.find((d) => d.d === 'output' && d.name === resolvedName);
          if (outp && outp.d === 'output') {
            if (fromId)
              addEdge(fromId, `output:${resolvedName}`, memberVia === 'when' ? 'when' : 'root');
            return shapeOfType(outp.type);
          }
        }
        return { k: 'unknown' };
      }
      case 'ctx': {
        if (expr.name === '$this' && sc.recordType) {
          if (fromId)
            addEdge(fromId, typeNodeId(sc.recordType), memberVia === 'when' ? 'when' : 'context');
          return { k: 'rec', name: sc.recordType };
        }
        if (expr.name === '$parent' && sc.recordType) {
          const parents = [...(parentRecs.get(sc.recordType) ?? [])].sort(cmpLex);
          if (parents.length === 1) {
            if (fromId)
              addEdge(fromId, typeNodeId(parents[0]), memberVia === 'when' ? 'when' : 'context');
            return { k: 'rec', name: parents[0] };
          }
          if (parents.length > 1) {
            if (fromId) {
              for (const p of parents)
                addEdge(fromId, typeNodeId(p), memberVia === 'when' ? 'when' : 'context');
            }
            return { k: 'union', arms: parents.map((name) => ({ k: 'rec', name })) };
          }
          if (fromId)
            addEdge(fromId, typeNodeId(sc.recordType), memberVia === 'when' ? 'when' : 'context');
          return { k: 'unknown' };
        }
        if (expr.name === '$root') {
          if (stripRoot?.typeName && typeDeclsGlobal.has(stripRoot.typeName)) {
            if (fromId)
              addEdge(
                fromId,
                typeNodeId(stripRoot.typeName),
                memberVia === 'when' ? 'when' : 'context',
              );
            return { k: 'rec', name: stripRoot.typeName };
          }
          if (singleRoots.length === 1 && fromId) {
            addEdge(fromId, singleRoots[0], memberVia === 'when' ? 'when' : 'context');
          }
          return { k: 'unknown' };
        }
        return { k: 'unknown' };
      }
      case 'referrers': {
        const imp = modEnvById.get(sc.mod.id)?.env.imports.get(expr.type);
        const targetType = imp ? imp.name : expr.type;
        if (fromId) {
          const owner = memberOwnerType(targetType, expr.member);
          if (recMemberDecls.get(targetType)?.has(expr.member)) {
            addEdge(fromId, `${owner}.${expr.member}`, memberVia === 'when' ? 'when' : 'referrers');
          } else if (typeDeclsGlobal.has(targetType)) {
            addEdge(fromId, typeNodeId(targetType), memberVia === 'when' ? 'when' : 'referrers');
          }
        }
        return { k: 'arr', elem: { k: 'ref', target: { k: 'rec', name: targetType } } };
      }
      case 'obj': {
        for (const en of expr.entries) {
          walkExpr(en.kind === 'spread' ? en.expr : en.val, fromId, sc, memberVia);
        }
        return { k: 'unknown' };
      }
      case 'arr': {
        const elems: StaticShape[] = [];
        for (const it of expr.items) {
          const sh = walkExpr(it.expr, fromId, sc, memberVia);
          elems.push(it.spread ? arrElemShape(sh) : sh);
        }
        const concrete = elems.filter((s) => s.k !== 'unknown');
        return {
          k: 'arr',
          elem:
            concrete.length === 1
              ? concrete[0]
              : concrete.length > 1
                ? { k: 'union', arms: concrete }
                : { k: 'unknown' },
        };
      }
      case 'comp': {
        const l2 = new Map(sc.locals);
        const sc2: ScopeNames = { ...sc, locals: l2 };
        for (const cl of expr.clauses) {
          const iterShape = walkExpr(cl.iter, fromId, sc2, memberVia);
          l2.set(cl.v, elemShapeOf(iterShape));
          for (const f of cl.filters) walkExpr(f, fromId, sc2, memberVia);
        }
        return { k: 'arr', elem: walkExpr(expr.head, fromId, sc2, memberVia) };
      }
      case 'mapcomp': {
        const l2 = new Map(sc.locals);
        const sc2: ScopeNames = { ...sc, locals: l2 };
        for (const cl of expr.clauses) {
          const iterShape = walkExpr(cl.iter, fromId, sc2, memberVia);
          l2.set(cl.v, elemShapeOf(iterShape));
          for (const f of cl.filters) walkExpr(f, fromId, sc2, memberVia);
        }
        walkExpr(expr.key, fromId, sc2, memberVia);
        return { k: 'map', val: walkExpr(expr.val, fromId, sc2, memberVia) };
      }
      case 'bin': {
        const ls = walkExpr(expr.l, fromId, sc, memberVia);
        walkExpr(expr.r, fromId, sc, memberVia);
        if (expr.op === '??') return ls;
        return { k: 'unknown' };
      }
      case 'un':
        return walkExpr(expr.x, fromId, sc, memberVia);
      case 'if': {
        walkExpr(expr.c, fromId, sc, memberVia);
        const ts = walkExpr(expr.t, fromId, sc, memberVia);
        const fs = walkExpr(expr.f, fromId, sc, memberVia);
        return ts.k !== 'unknown' ? ts : fs;
      }
      case 'lambda': {
        const l2 = new Map(sc.locals);
        for (const p of expr.params) l2.set(p, { k: 'unknown' });
        walkExpr(expr.body, fromId, { ...sc, locals: l2 }, memberVia);
        return { k: 'unknown' };
      }
      case 'call': {
        const sp = stdCallPath(expr.fn);
        if (sp && sp.length === 3 && sp[1] === 'array' && HIGHER_ORDER_ARRAY_METHODS.has(sp[2])) {
          const iterShape = expr.args[0]
            ? walkExpr(expr.args[0], fromId, sc, memberVia)
            : ({ k: 'unknown' } as const);
          const elem = arrElemShape(iterShape);
          const mName = sp[2];
          if (mName === 'fold' || mName === 'reduce') {
            if (expr.args[1]) walkExpr(expr.args[1], fromId, sc, memberVia);
            const cb = expr.args[2];
            if (cb?.e === 'lambda') {
              const l2 = new Map(sc.locals);
              if (cb.params[0]) l2.set(cb.params[0], { k: 'unknown' });
              if (cb.params[1]) l2.set(cb.params[1], elem);
              walkExpr(cb.body, fromId, { ...sc, locals: l2 }, memberVia);
            } else if (cb) {
              walkExpr(cb, fromId, sc, memberVia);
            }
            return { k: 'unknown' };
          }
          const cb = expr.args[1];
          let bodyShape: StaticShape = { k: 'unknown' };
          if (cb?.e === 'lambda') {
            const l2 = new Map(sc.locals);
            if (cb.params[0]) l2.set(cb.params[0], elem);
            bodyShape = walkExpr(cb.body, fromId, { ...sc, locals: l2 }, memberVia);
          } else if (cb) {
            walkExpr(cb, fromId, sc, memberVia);
          }
          for (let i = 2; i < expr.args.length; i++) walkExpr(expr.args[i], fromId, sc, memberVia);
          if (mName === 'filter' || mName === 'sortBy') return { k: 'arr', elem };
          if (mName === 'map') return { k: 'arr', elem: bodyShape };
          if (mName === 'flatMap') return { k: 'arr', elem: arrElemShape(bodyShape) };
          if (mName === 'find' || mName === 'first') return elem;
          return { k: 'unknown' };
        }
        walkExpr(expr.fn, fromId, sc, memberVia);
        for (const a of expr.args) walkExpr(a, fromId, sc, memberVia);
        return { k: 'unknown' };
      }
      case 'member': {
        if (expr.x.e === 'name') {
          const lm = modEnvById.get(sc.mod.id);
          const ns = lm?.env.namespaces.get(expr.x.name);
          if (ns) {
            const exp = ns.exports.get(expr.name);
            if (exp) {
              if (constDeclsGlobal.has(exp.name)) {
                if (fromId)
                  addEdge(fromId, `const:${exp.name}`, memberVia === 'when' ? 'when' : 'const');
                const c = constDeclsGlobal.get(exp.name)!;
                return c.type ? shapeOfType(c.type) : { k: 'unknown' };
              }
              if (funcDeclsGlobal.has(exp.name)) {
                if (fromId)
                  addEdge(fromId, `func:${exp.name}`, memberVia === 'when' ? 'when' : 'func');
                const f = funcDeclsGlobal.get(exp.name)!;
                return f.ret ? shapeOfType(f.ret) : { k: 'unknown' };
              }
            }
            return { k: 'unknown' };
          }
        }
        const target = walkExpr(expr.x, fromId, sc, memberVia);
        return emitMemberRead(fromId, target, expr.name, sc, false, memberVia);
      }
      case 'index': {
        const target = walkExpr(expr.x, fromId, sc, memberVia);
        walkExpr(expr.i, fromId, sc, memberVia);
        return elemShapeOf(target);
      }
      case 'with': {
        const base = walkExpr(expr.base, fromId, sc, memberVia);
        walkExpr(expr.patch, fromId, sc, memberVia);
        return base;
      }
      case 'match': {
        const subj = walkExpr(expr.subject, fromId, sc, memberVia);
        const armShapes: StaticShape[] = [];
        for (const arm of expr.arms) {
          const l2 = new Map(sc.locals);
          let armVarShape = subj;
          if (arm.type) {
            if (fromId) walkTypeEdges(arm.type, fromId, sc, 'type');
            armVarShape = shapeOfType(arm.type, sc.typeParams);
          }
          l2.set(arm.v, armVarShape);
          armShapes.push(walkExpr(arm.body, fromId, { ...sc, locals: l2 }, memberVia));
        }
        const concrete = armShapes.filter((s) => s.k !== 'unknown');
        return concrete.length === 1
          ? concrete[0]
          : concrete.length > 1
            ? { k: 'union', arms: concrete }
            : { k: 'unknown' };
      }
    }
  };

  const walkRecordDeclMembers = (
    list: IrMember[],
    recName: string,
    sc: ScopeNames,
    guards: IrExpr[],
  ) => {
    const tLabel = renameType(recName);
    for (const mem of list) {
      if (
        mem.m === 'required' ||
        mem.m === 'optional' ||
        mem.m === 'defaulted' ||
        mem.m === 'derived' ||
        mem.m === 'hidden'
      ) {
        const memId = `${tLabel}.${mem.name}`;
        addNode({ id: memId, module: sc.mod.id, kind: 'member', memberKind: mem.m });
        for (const g of guards) walkExpr(g, memId, sc, 'when');
        if (mem.type) walkTypeEdges(mem.type, memId, sc, 'type');
        if (mem.m === 'defaulted' || mem.m === 'derived' || mem.m === 'hidden') {
          walkExpr(mem.expr, memId, sc, 'member');
        }
      } else if (mem.m === 'assert') {
        const sev: IrSeverity = !mem.tail
          ? 'error'
          : mem.tail.t === 'inline'
            ? mem.tail.severity
            : (diagSev.get(mem.tail.name) ?? 'error');
        const assertId = `${tLabel}#${mem.name}`;
        addNode({ id: assertId, module: sc.mod.id, kind: 'assert', severity: sev });
        for (const g of guards) walkExpr(g, assertId, sc, 'when');
        walkExpr(mem.cond, assertId, sc, 'member');
        if (mem.tail?.t === 'inline') {
          for (const p of mem.tail.template) {
            if (p.k === 'expr') walkExpr(p.expr, assertId, sc, 'member');
          }
        } else if (mem.tail?.t === 'ref') {
          if (diagDeclsGlobal.has(mem.tail.name))
            addEdge(assertId, `diagnostic:${mem.tail.name}`, 'diagnostic');
          for (const a of mem.tail.args) walkExpr(a, assertId, sc, 'member');
        }
      } else if (mem.m === 'when') {
        walkRecordDeclMembers(mem.body, recName, sc, [...guards, mem.cond]);
      }
    }
  };

  for (const mod of envelope.modules) {
    for (const decl of mod.declarations) {
      const tParams = new Set<string>();
      if (decl.d === 'type') {
        for (const p of decl.params ?? []) tParams.add(p.name);
        const tId = typeNodeId(decl.name);
        const baseSc: ScopeNames = {
          mod,
          typeParams: tParams,
          recordType: decl.name,
          locals: new Map(),
        };
        if (decl.type.k === 'record') {
          walkRecordDeclMembers(decl.type.members, decl.name, baseSc, []);
        } else if (decl.type.k === 'named' && decl.type.ext?.k === 'record') {
          if (typeDeclsGlobal.has(decl.type.name)) addEdge(tId, typeNodeId(decl.type.name), 'type');
          walkRecordDeclMembers(decl.type.ext.members, decl.name, baseSc, []);
        } else {
          walkTypeEdges(decl.type, tId, { mod, typeParams: tParams, locals: new Map() }, 'type');
        }
        if (decl.tail?.t === 'inline') {
          for (const p of decl.tail.template) {
            if (p.k === 'expr') walkExpr(p.expr, tId, baseSc, 'member');
          }
        } else if (decl.tail?.t === 'ref') {
          if (diagDeclsGlobal.has(decl.tail.name))
            addEdge(tId, `diagnostic:${decl.tail.name}`, 'diagnostic');
          for (const a of decl.tail.args) walkExpr(a, tId, baseSc, 'member');
        }
      } else if (decl.d === 'diagnostic') {
        const dId = `diagnostic:${decl.name}`;
        const locals = new Map<string, StaticShape>();
        const sc: ScopeNames = { mod, typeParams: new Set(), locals };
        for (const p of decl.params) {
          walkTypeEdges(p.type, dId, sc, 'type');
          locals.set(p.name, shapeOfType(p.type));
        }
        for (const p of decl.template) {
          if (p.k === 'expr') walkExpr(p.expr, dId, sc, 'member');
        }
      } else if (decl.d === 'const') {
        const cId = `const:${decl.name}`;
        const sc: ScopeNames = { mod, typeParams: new Set(), locals: new Map() };
        if (decl.type) walkTypeEdges(decl.type, cId, sc, 'type');
        walkExpr(decl.expr, cId, sc, 'member');
      } else if (decl.d === 'func') {
        const fId = `func:${decl.name}`;
        const locals = new Map<string, StaticShape>();
        const sc: ScopeNames = { mod, typeParams: new Set(), locals };
        for (const p of decl.params) {
          walkTypeEdges(p.type, fId, sc, 'type');
          locals.set(p.name, shapeOfType(p.type));
        }
        if (decl.ret) walkTypeEdges(decl.ret, fId, sc, 'type');
        walkExpr(decl.body, fId, sc, 'member');
      } else if (decl.d === 'input') {
        if (stripRoot?.inputName && decl.name === stripRoot.inputName) continue;
        const iId = `input:${decl.name}`;
        const sc: ScopeNames = { mod, typeParams: new Set(), locals: new Map() };
        walkTypeEdges(decl.type, iId, sc, 'type');
        if (decl.fallback) walkExpr(decl.fallback, iId, sc, 'member');
      } else if (decl.d === 'output') {
        const oId = `output:${decl.name}`;
        const sc: ScopeNames = { mod, typeParams: new Set(), locals: new Map() };
        walkTypeEdges(decl.type, oId, sc, 'type');
        walkExpr(decl.expr, oId, sc, 'member');
      } else if (decl.d === 'dimension') {
        const dimId = `dimension:${decl.name}`;
        for (const term of decl.terms ?? []) {
          addEdge(dimId, ensureDimensionNode(term.name, mod.id), 'bound');
        }
      } else if (decl.d === 'unit') {
        const uId = `unit:${decl.name}`;
        if (decl.dim) addEdge(uId, ensureDimensionNode(decl.dim, mod.id), 'bound');
        if (decl.base) addEdge(uId, ensureUnitNode(decl.base, mod.id), 'bound');
        if (decl.factor) {
          walkExpr(decl.factor, uId, { mod, typeParams: new Set(), locals: new Map() }, 'member');
        }
      }
    }
  }

  const nodes = [...nodesMap.values()].sort((a, b) => cmpLex(a.id, b.id));
  const edges = [...edgeMap.values()].sort(
    (a, b) => cmpLex(a.from, b.from) || cmpLex(a.to, b.to) || cmpLex(a.via, b.via),
  );
  const allIds = new Set<string>(nodes.map((n) => n.id));
  for (const e of edges) {
    allIds.add(e.from);
    allIds.add(e.to);
  }
  const sortedIds = [...allIds].sort(cmpLex);
  const forwardSets = new Map<string, Set<string>>();
  const reverseSets = new Map<string, Set<string>>();
  for (const id of sortedIds) {
    forwardSets.set(id, new Set());
    reverseSets.set(id, new Set());
  }
  for (const e of edges) {
    forwardSets.get(e.from)!.add(e.to);
    reverseSets.get(e.to)!.add(e.from);
  }
  const forward: Record<string, string[]> = {};
  const reverse: Record<string, string[]> = {};
  for (const id of sortedIds) {
    forward[id] = [...forwardSets.get(id)!].sort(cmpLex);
    reverse[id] = [...reverseSets.get(id)!].sort(cmpLex);
  }
  return {
    nodes,
    edges,
    forward,
    reverse,
    forwardTransitive: computeTransitiveMap(sortedIds, forward),
    reverseTransitive: computeTransitiveMap(sortedIds, reverse),
  };
}

function normalizeEngineNodeKey(rawKey: string, stripRoot?: string): string | null {
  if (rawKey.startsWith('round:')) return null;
  if (rawKey.startsWith('snapshot:')) return normalizeEngineNodeKey(rawKey.slice(9), stripRoot);
  if (rawKey.startsWith('const:')) {
    const body = rawKey.slice(6);
    const bar = body.indexOf('|');
    return `const:${bar >= 0 ? body.slice(bar + 1) : body}`;
  }
  if (rawKey.startsWith('edge:')) {
    const parts = rawKey.slice(5).split('|');
    if (parts.length >= 3) {
      const target = normalizeTracePath(parts.slice(2).join('|'), stripRoot);
      return `edge:${parts[0]}|${parts[1]}|${target}`;
    }
    return rawKey;
  }
  if (rawKey.startsWith('assert:')) {
    const body = rawKey.slice(7);
    const hash = body.indexOf('#');
    if (hash >= 0) {
      return `assert:${normalizeTracePath(body.slice(0, hash), stripRoot)}${body.slice(hash)}`;
    }
    return `assert:${normalizeTracePath(body, stripRoot)}`;
  }
  if (rawKey.startsWith('root:')) {
    const rName = rawKey.slice(5);
    return `root:${stripRoot && rName === stripRoot ? '$' : rName}`;
  }
  if (rawKey.startsWith('value:')) {
    return `value:${normalizeTracePath(rawKey.slice(6), stripRoot)}`;
  }
  return normalizeTracePath(rawKey, stripRoot);
}

function buildRuntimeDependencyTrace<Out = unknown>(
  entry: Module,
  eng: any,
  diagnostics: CoreDiagnostic[],
  stripRoot?: string,
): RuntimeDependencyTrace<Out> {
  const issues = diagnostics.map((d) => coreDiagToSchemaIssue(d, stripRoot));
  const ok = !diagnostics.some((d) => d.severity === 'error');
  const insts: RecInst[] = entry.env.registry ?? [];
  const instByNormPath = new Map<string, RecInst>();
  for (const inst of insts) {
    instByNormPath.set(normalizeTracePath(pathStr(inst.path), stripRoot), inst);
  }

  const instances: RuntimeInstanceNode[] = [];
  const instancesByTypeSets = new Map<string, Set<string>>();
  for (const inst of insts) {
    const p = normalizeTracePath(pathStr(inst.path), stripRoot);
    const parentPath = inst.parent
      ? normalizeTracePath(pathStr(inst.parent.path), stripRoot)
      : null;
    const node: RuntimeInstanceNode = {
      path: p,
      ...(inst.typeName ? { type: inst.typeName } : {}),
      parent: parentPath,
    };
    instances.push(node);
    if (inst.typeName) {
      (
        instancesByTypeSets.get(inst.typeName) ??
        instancesByTypeSets.set(inst.typeName, new Set()).get(inst.typeName)!
      ).add(p);
    }
  }
  instances.sort((a, b) => cmpLex(a.path, b.path));
  const instancesByType: Record<string, string[]> = {};
  for (const ty of [...instancesByTypeSets.keys()].sort(cmpLex)) {
    instancesByType[ty] = [...instancesByTypeSets.get(ty)!].sort(cmpLex);
  }

  const refs: RuntimeRefEdge[] = [];
  const refSeen = new Set<string>();
  const collectRefValue = (
    fromPath: string,
    member: string,
    slotPath: string,
    v: unknown,
  ): void => {
    if (isRef(v)) {
      const toPath = normalizeTracePath(pathStr((v as { segs: Seg[] }).segs), stripRoot);
      const targetType = instByNormPath.get(toPath)?.typeName;
      const key = `${fromPath}\0${member}\0${slotPath}\0${toPath}`;
      if (!refSeen.has(key)) {
        refSeen.add(key);
        refs.push({
          from: fromPath,
          member,
          slotPath,
          to: toPath,
          ...(targetType ? { targetType } : {}),
        });
      }
      return;
    }
    if (isArr(v)) {
      (v as { items: unknown[] }).items.forEach((it, idx) =>
        collectRefValue(fromPath, member, `${slotPath}[${idx}]`, it),
      );
      return;
    }
    if (isMap(v)) {
      for (const [k, mv] of (v as { entries: Map<string, unknown> }).entries) {
        collectRefValue(fromPath, member, `${slotPath}[${JSON.stringify(k)}]`, mv);
      }
    }
  };
  for (const inst of insts) {
    const fromPath = normalizeTracePath(pathStr(inst.path), stripRoot);
    for (const [member, slot] of inst.slots) {
      if (slot.state === 'ok') {
        collectRefValue(fromPath, member, `${fromPath}.${member}`, slot.value);
      }
    }
  }
  refs.sort(
    (a, b) => cmpLex(a.from, b.from) || cmpLex(a.slotPath, b.slotPath) || cmpLex(a.to, b.to),
  );
  const outboundRefs: Record<string, RuntimeRefEdge[]> = {};
  const inboundRefs: Record<string, RuntimeRefEdge[]> = {};
  for (const r of refs) {
    (outboundRefs[r.from] ??= []).push(r);
    (inboundRefs[r.to] ??= []).push(r);
  }

  const rawTrace: ConstraintTraceEntry[] = (eng?.constraintTrace as ConstraintTraceEntry[]) ?? [];
  const constraints: RuntimeConstraintStatus[] = rawTrace
    .map((c) => {
      const normReads = [
        ...new Set(
          c.reads
            .map((r) => normalizeEngineNodeKey(r, stripRoot))
            .filter((x): x is string => x !== null),
        ),
      ].sort(cmpLex);
      return {
        id: normalizeEngineNodeKey(c.id, stripRoot) ?? c.id,
        instance: normalizeTracePath(c.instance, stripRoot),
        ...(c.type ? { type: c.type } : {}),
        name: c.name,
        severity: c.severity,
        status: c.status,
        reads: normReads,
      };
    })
    .sort((a, b) => cmpLex(a.id, b.id));

  const forwardSets = new Map<string, Set<string>>();
  const ensureKey = (k: string): Set<string> => {
    let s = forwardSets.get(k);
    if (!s) {
      s = new Set();
      forwardSets.set(k, s);
    }
    return s;
  };
  for (const c of constraints) {
    const fSet = ensureKey(c.id);
    for (const r of c.reads) {
      fSet.add(r);
      ensureKey(r);
    }
  }
  const rawReads: Map<string, Set<string>> = eng?.reads ?? new Map();
  for (const [readerRaw, depsRaw] of rawReads) {
    const reader = normalizeEngineNodeKey(readerRaw, stripRoot);
    if (!reader) continue;
    const fSet = ensureKey(reader);
    for (const depRaw of depsRaw) {
      const dep = normalizeEngineNodeKey(depRaw, stripRoot);
      if (!dep || dep === reader) continue;
      fSet.add(dep);
      ensureKey(dep);
      if (dep.startsWith('edge:')) {
        const parts = dep.slice(5).split('|');
        const edgeType = parts[0];
        const edgeMember = parts[1];
        const edgeSet = ensureKey(dep);
        for (const cand of insts) {
          if (cand.typeName !== edgeType || !cand.slots.has(edgeMember)) continue;
          const slotKey = `${normalizeTracePath(pathStr(cand.path), stripRoot)}.${edgeMember}`;
          edgeSet.add(slotKey);
          ensureKey(slotKey);
        }
      }
    }
  }
  for (const inst of instances) {
    const rawInst = instByNormPath.get(inst.path);
    if (!rawInst) continue;
    for (const [member, slot] of rawInst.slots) {
      if (slot.kind !== 'opt' || slot.state !== 'absent') {
        ensureKey(`${inst.path}.${member}`);
      }
    }
  }

  const allKeys = [...forwardSets.keys()].sort(cmpLex);
  const reverseSets = new Map<string, Set<string>>();
  for (const k of allKeys) reverseSets.set(k, new Set());
  for (const [reader, deps] of forwardSets) {
    for (const dep of deps) reverseSets.get(dep)!.add(reader);
  }
  const forward: Record<string, string[]> = {};
  const reverse: Record<string, string[]> = {};
  for (const k of allKeys) {
    forward[k] = [...forwardSets.get(k)!].sort(cmpLex);
    reverse[k] = [...reverseSets.get(k)!].sort(cmpLex);
  }

  return {
    ok,
    issues,
    instances,
    instancesByType,
    refs,
    outboundRefs,
    inboundRefs,
    constraints,
    forward,
    reverse,
    forwardTransitive: computeTransitiveMap(allKeys, forward),
    reverseTransitive: computeTransitiveMap(allKeys, reverse),
  };
}

function runtimeValueToCoreValue(eng: any, v: Value, rootName: string): CoreValue {
  if (v === null) return cv.null();
  if (typeof v === 'boolean') return cv.bool(v);
  if (typeof v === 'number') {
    if (!Number.isFinite(v)) return cv.null();
    return cv.float(v === 0 ? 0 : v);
  }
  if (typeof v === 'bigint') return cv.int(v);
  if (typeof v === 'string') return cv.str(v);
  if (isRef(v)) return cv.str(pathStr(v.segs, rootName));
  if (isArr(v)) {
    const out: CoreValue[] = new Array(v.items.length);
    for (let i = 0; i < v.items.length; i += 1) {
      out[i] = runtimeValueToCoreValue(eng, v.items[i], rootName);
    }
    return cv.arr(out);
  }
  if (isMap(v)) {
    const entries: [string, CoreValue][] = [];
    for (const [k, mv] of v.entries) {
      entries.push([k, runtimeValueToCoreValue(eng, mv, rootName)]);
    }
    return cv.obj(entries);
  }
  if (isRec(v)) {
    for (const s of v.slots.values()) {
      if (!s.hidden && s.state !== 'ok' && s.state !== 'absent' && s.state !== 'invalid') {
        return jsonToCoreValue(eng.serialize(v, rootName) as string);
      }
    }
    const entries: [string, CoreValue][] = [];
    const seen = new Set<string>();
    for (const k of v.entryOrder) {
      const s = v.slots.get(k);
      if (s !== undefined) {
        if (!s.hidden && s.kind !== 'der' && s.state === 'ok' && s.value !== ABSENT) {
          seen.add(k);
          entries.push([k, runtimeValueToCoreValue(eng, s.value, rootName)]);
        }
      } else if (v.extras.has(k)) {
        seen.add(k);
        entries.push([k, runtimeValueToCoreValue(eng, v.extras.get(k), rootName)]);
      }
    }
    for (const [k, s] of v.slots) {
      if (seen.has(k) || s.hidden || s.kind === 'der' || s.state !== 'ok' || s.value === ABSENT) {
        continue;
      }
      seen.add(k);
      entries.push([k, runtimeValueToCoreValue(eng, s.value, rootName)]);
    }
    for (const [k, ev] of v.extras) {
      if (!seen.has(k)) {
        seen.add(k);
        entries.push([k, runtimeValueToCoreValue(eng, ev, rootName)]);
      }
    }
    for (const [k, s] of v.slots) {
      if (seen.has(k) || s.hidden || s.state !== 'ok' || s.value === ABSENT) {
        continue;
      }
      entries.push([k, runtimeValueToCoreValue(eng, s.value, rootName)]);
    }
    return cv.obj(entries);
  }
  return jsonToCoreValue(eng.serialize(v, rootName) as string);
}

/** Compiled, static-checked Decl universe ready for validation, evaluation, and inspection. */
export class CompiledModel {
  private readonly entryFile: string;
  private readonly compileDiags: CoreDiagnostic[];
  private readonly summary: ModelSummary;
  private readonly isPortable: boolean;
  readonly envelope: IrEnvelope;
  readonly linkedModules: Module[];
  readonly linkedEntry: Module;
  readonly programsCache: Programs;
  private readonly staticDepsCache = new Map<string, StaticDependencyGraph>();

  constructor(
    entryFile: string,
    compileDiags: CoreDiagnostic[],
    summary: ModelSummary,
    portable: boolean,
    envelope: IrEnvelope,
    linkedModules: Module[],
    linkedEntry: Module,
  ) {
    this.entryFile = entryFile;
    this.compileDiags = compileDiags;
    this.summary = summary;
    this.isPortable = portable;
    this.envelope = envelope;
    this.linkedModules = linkedModules;
    this.linkedEntry = linkedEntry;
    this.programsCache = new Programs();
  }

  /** Return static diagnostics produced during linking and semantic checking. */
  check(): CoreDiagnostic[] {
    return [...this.compileDiags];
  }

  /** Return the deterministic structural summary of the compiled model. */
  inspect(): ModelSummary {
    return this.summary;
  }

  /** Return compile-time bidirectional dependency graph across types, members, constraints, diagnostics, bounds, and refs. */
  dependencies(options?: { stripRoot?: StripRootSpec }): StaticDependencyGraph {
    const cacheKey = `${options?.stripRoot?.typeName ?? ''}\0${options?.stripRoot?.inputName ?? ''}`;
    let hit = this.staticDepsCache.get(cacheKey);
    if (!hit) {
      hit = buildStaticDependencyGraph(this.envelope, this.linkedModules, options?.stripRoot);
      this.staticDepsCache.set(cacheKey, hit);
    }
    return hit;
  }

  /** Return direct or transitive upstream dependencies read/referenced by `id`. */
  depsOf(id: string, options?: DependencyQueryOptions & { stripRoot?: StripRootSpec }): string[] {
    const graph = this.dependencies({ stripRoot: options?.stripRoot });
    const map = options?.transitive ? graph.forwardTransitive : graph.forward;
    return map[id] ? [...map[id]] : [];
  }

  /** Return direct or transitive downstream dependents impacted by `id`. */
  dependentsOf(
    id: string,
    options?: DependencyQueryOptions & { stripRoot?: StripRootSpec },
  ): string[] {
    const graph = this.dependencies({ stripRoot: options?.stripRoot });
    const map = options?.transitive ? graph.reverseTransitive : graph.reverse;
    return map[id] ? [...map[id]] : [];
  }

  private resetLinkedUniverse(): void {
    this.linkedEntry.env.roots.clear();
    this.linkedEntry.env.registry.splice(0);
    this.linkedEntry.env.diagnostics.length = 0;
    for (const mod of this.linkedModules) {
      mod.env.muted = 0;
      mod.env.onConstDiag = undefined;
      for (const c of mod.env.consts.values()) {
        c.state = 'unforced';
        delete c.value;
      }
    }
  }

  private bindInputs(
    modules: Module[],
    inputs?: Record<string, CoreInput>,
  ): { binds?: { module?: Module; input: string; raw: unknown }[]; error?: CoreDiagnostic } {
    const binds: { module?: Module; input: string; raw: unknown }[] = [];
    for (const [name, src] of Object.entries(inputs ?? {})) {
      const mod = modules.find((mItem) => mItem.env.inputs.has(name));
      if (!mod) {
        return {
          error: makeCoreDiagnostic(this.entryFile, 'error', `no input named ${name}`, name, {
            code: 'E5002',
          }),
        };
      }
      let raw: unknown;
      try {
        if (src.kind === 'json') {
          JSON.parse(src.text);
          raw = readJson(src.text);
        } else {
          raw = coreValueToRaw(src.value);
        }
      } catch (err: any) {
        return {
          error: makeCoreDiagnostic(
            this.entryFile,
            'error',
            src.kind === 'json'
              ? 'bound document is not well-formed JSON'
              : `bound document cannot be parsed: ${err?.message ?? String(err)}`,
            name,
            { code: 'E6004' },
          ),
        };
      }
      binds.push({ module: mod, input: name, raw });
    }
    return { binds };
  }

  private runWithInputs(
    inputs?: Record<string, CoreInput>,
    opts?: { track?: boolean; tracePerConstraint?: boolean },
  ): {
    entry?: Module;
    eng?: any;
    diagnostics: CoreDiagnostic[];
  } {
    this.resetLinkedUniverse();
    const bound = this.bindInputs(this.linkedModules, inputs);
    if (bound.error) {
      return {
        entry: this.linkedEntry,
        diagnostics: [...this.compileDiags, bound.error],
      };
    }
    const { eng, diags } = runUniverse(this.linkedModules, this.linkedEntry, bound.binds ?? [], {
      programs: this.programsCache,
      track: opts?.track,
      tracePerConstraint: opts?.tracePerConstraint,
    });
    const runtimeDiags = diags.map((d) => diagToCoreDiagnostic(this.entryFile, d));
    return {
      entry: this.linkedEntry,
      eng,
      diagnostics: [...this.compileDiags, ...runtimeDiags],
    };
  }

  /** Validate bound inputs (or fallbacks) and return compile warnings + runtime diagnostics. */
  validate(inputs?: Record<string, CoreInput>): ValidateResult {
    const res = this.runWithInputs(inputs);
    return {
      ok: !res.diagnostics.some((d) => d.severity === 'error'),
      diagnostics: res.diagnostics,
      portable: this.isPortable,
    };
  }

  /** Evaluate requested or exported entry outputs, returning canonical JSON and lossless `CoreValue`s. */
  evaluate(options?: EvaluateOptions): EvaluateResult {
    return this.evaluateWithOutputs(options, true);
  }

  /** Evaluate requested or exported entry outputs directly to `CoreValue`s without JSON serialization round-trip. */
  evaluateValueOnly(options?: EvaluateOptions): Omit<EvaluateResult, 'outputsJson'> {
    const res = this.evaluateWithOutputs(options, false);
    return {
      ok: res.ok,
      outputsValue: res.outputsValue,
      diagnostics: res.diagnostics,
      portable: res.portable,
    };
  }

  private evaluateWithOutputs(
    options: EvaluateOptions | undefined,
    includeJson: boolean,
  ): EvaluateResult {
    const res = this.runWithInputs(options?.inputs);
    const entry = res.entry;
    const eng = res.eng;
    if (!entry || !eng || res.diagnostics.some((d) => d.severity === 'error')) {
      return {
        ok: false,
        outputsJson: {},
        outputsValue: {},
        diagnostics: res.diagnostics,
        portable: this.isPortable,
      };
    }
    const names =
      options?.outputs ??
      entry.env.outputs.filter((o: any) => o.exported).map((o: any) => o.name as string);
    const outputsJson: Record<string, string> = {};
    const outputsValue: Record<string, CoreValue> = {};
    for (const name of names) {
      if (!entry.env.roots.has(name)) {
        return {
          ok: false,
          outputsJson: {},
          outputsValue: {},
          diagnostics: [
            ...res.diagnostics,
            makeCoreDiagnostic(this.entryFile, 'error', `no root named ${name}`, name, {
              code: 'E5002',
            }),
          ],
          portable: this.isPortable,
        };
      }
      const rootVal = entry.env.roots.get(name);
      if (includeJson) {
        const jsonText = eng.serialize(rootVal, name) as string;
        outputsJson[name] = jsonText;
        outputsValue[name] = jsonToCoreValue(jsonText);
      } else {
        outputsValue[name] = runtimeValueToCoreValue(eng, rootVal, name);
      }
    }
    return {
      ok: true,
      outputsJson,
      outputsValue,
      diagnostics: res.diagnostics,
      portable: this.isPortable,
    };
  }

  /** Execute an opt-in tracked run returning instances, `ref<T>` links, per-constraint traces, and forward/reverse read maps. */
  traceDependencies(
    inputs?: Record<string, CoreInput>,
    options?: { stripRoot?: string; outputs?: string[] },
  ): RuntimeDependencyTrace {
    const res = this.runWithInputs(inputs, { track: true, tracePerConstraint: true });
    const trace = buildRuntimeDependencyTrace(
      res.entry ?? this.linkedEntry,
      res.eng,
      res.diagnostics,
      options?.stripRoot,
    );
    if (trace.ok && res.entry && res.eng) {
      const names =
        options?.outputs ??
        res.entry.env.outputs.filter((o: any) => o.exported).map((o: any) => o.name as string);
      if (names.length > 0) {
        const outputsJson: Record<string, string> = {};
        const outputsValue: Record<string, CoreValue> = {};
        for (const name of names) {
          if (res.entry.env.roots.has(name)) {
            const jsonText = res.eng.serialize(res.entry.env.roots.get(name), name) as string;
            outputsJson[name] = jsonText;
            outputsValue[name] = jsonToCoreValue(jsonText);
          }
        }
        trace.outputsJson = outputsJson;
        trace.outputsValue = outputsValue;
      }
    }
    return trace;
  }
}

/** Compile and statically validate an `IrEnvelope` without touching the filesystem or running `E4052`. */
export function compileModel(envelope: IrEnvelope, options?: CompileOptions): CompileResult {
  const entryMod = envelope?.modules?.find((mItem) => mItem.id === envelope.entry);
  const entryFile = entryMod?.origin?.source ?? envelope?.entry ?? '<ir>';
  const structural = validateIrEnvelope(envelope, entryFile);
  const portable = Array.isArray(envelope?.extensions) && envelope.extensions.length === 0;
  if (structural.length) {
    return { ok: false, diagnostics: structural, portable };
  }
  const allowed = new Set(options?.allowExtensions ?? []);
  const disallowed = envelope.extensions.filter((ext) => !allowed.has(ext));
  if (disallowed.length) {
    return {
      ok: false,
      diagnostics: disallowed.map((ext) =>
        makeCoreDiagnostic(
          entryFile,
          'error',
          `non-portable extension "${ext}" is not permitted in portable compilation mode`,
          '$.extensions',
          { code: 'E1003' },
        ),
      ),
      portable: false,
    };
  }

  const unitsMeta: CompiledUnitMeta[] = envelope.modules.map((mod) => {
    const decls = irToDecls(mod);
    const declSources = new Map<object, string>();
    for (let i = 0; i < mod.declarations.length; i++) {
      const origSrc = mod.declarations[i].origin?.source;
      if (origSrc && decls[i].loc) declSources.set(decls[i].loc!, origSrc);
    }
    return {
      id: mod.id,
      defaultSource: mod.origin?.source ?? mod.id,
      declSources,
      unit: { id: mod.id, decls },
    };
  });
  const metaById = new Map(unitsMeta.map((u) => [u.id, u]));

  const linked = linkModules(
    unitsMeta.map((u) => u.unit),
    envelope.entry,
  );
  const tagMetaDiag = (meta: CompiledUnitMeta | undefined, diag: Diag): CoreDiagnostic => {
    const file = (diag.loc && meta?.declSources.get(diag.loc)) ?? meta?.defaultSource ?? entryFile;
    return diagToCoreDiagnostic(file, diag);
  };

  const diagnostics: CoreDiagnostic[] = sortDiags(linked.diags).map((diag) =>
    tagMetaDiag(metaById.get(entryMod!.id), diag),
  );
  for (const mod of linked.modules) {
    const meta = metaById.get(mod.path);
    for (const diag of checkSemanticModule(mod.decls, mod.env)) {
      diagnostics.push(tagMetaDiag(meta, diag));
    }
    mod.env.onConstDiag = undefined;
  }
  const hasErr = diagnostics.some((diag) => diag.severity === 'error') || !linked.entry;
  if (hasErr) {
    return { ok: false, diagnostics, portable };
  }
  const summary = buildSummary(envelope, portable);
  return {
    ok: true,
    model: new CompiledModel(
      entryFile,
      diagnostics,
      summary,
      portable,
      envelope,
      linked.modules,
      linked.entry!,
    ),
    diagnostics,
    portable,
  };
}
