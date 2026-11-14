/**
 * Lossless programmatic model builders, `CoreValue` / `CoreInput` data types,
 * portable compiler, evaluator, validator, and structural inspector backed by `decl-ir/v1`.
 */
import { checkSemanticModule } from './checker.ts';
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
import { linkModules, runUniverse } from './module.ts';
import type { Module, ModuleUnit } from './module.ts';
import { readJson, sortDiags } from './semantics.ts';
import type { Diag } from './semantics.ts';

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

/** Compiled, static-checked Decl universe ready for validation, evaluation, and inspection. */
export class CompiledModel {
  private readonly entryId: string;
  private readonly entryFile: string;
  private readonly units: CompiledUnitMeta[];
  private readonly compileDiags: CoreDiagnostic[];
  private readonly summary: ModelSummary;
  private readonly isPortable: boolean;

  constructor(
    entryId: string,
    entryFile: string,
    units: CompiledUnitMeta[],
    compileDiags: CoreDiagnostic[],
    summary: ModelSummary,
    portable: boolean,
  ) {
    this.entryId = entryId;
    this.entryFile = entryFile;
    this.units = units;
    this.compileDiags = compileDiags;
    this.summary = summary;
    this.isPortable = portable;
  }

  /** Return static diagnostics produced during linking and semantic checking. */
  check(): CoreDiagnostic[] {
    return [...this.compileDiags];
  }

  /** Return the deterministic structural summary of the compiled model. */
  inspect(): ModelSummary {
    return this.summary;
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
            `bound document cannot be parsed: ${err?.message ?? String(err)}`,
            name,
            { code: 'E6004' },
          ),
        };
      }
      binds.push({ module: mod, input: name, raw });
    }
    return { binds };
  }

  private runWithInputs(inputs?: Record<string, CoreInput>): {
    entry?: Module;
    eng?: any;
    diagnostics: CoreDiagnostic[];
  } {
    const linked = linkModules(
      this.units.map((u) => u.unit),
      this.entryId,
    );
    if (!linked.entry) {
      return { diagnostics: [...this.compileDiags] };
    }
    const bound = this.bindInputs(linked.modules, inputs);
    if (bound.error) {
      return { diagnostics: [...this.compileDiags, bound.error] };
    }
    const { eng, diags } = runUniverse(linked.modules, linked.entry, bound.binds ?? []);
    const runtimeDiags = diags.map((d) => diagToCoreDiagnostic(this.entryFile, d));
    return {
      entry: linked.entry,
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
      const jsonText = eng.serialize(entry.env.roots.get(name), name) as string;
      outputsJson[name] = jsonText;
      outputsValue[name] = jsonToCoreValue(jsonText);
    }
    return {
      ok: true,
      outputsJson,
      outputsValue,
      diagnostics: res.diagnostics,
      portable: this.isPortable,
    };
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
  }
  const hasErr = diagnostics.some((diag) => diag.severity === 'error') || !linked.entry;
  if (hasErr) {
    return { ok: false, diagnostics, portable };
  }
  const summary = buildSummary(envelope, portable);
  return {
    ok: true,
    model: new CompiledModel(envelope.entry, entryFile, unitsMeta, diagnostics, summary, portable),
    diagnostics,
    portable,
  };
}
