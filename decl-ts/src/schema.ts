/**
 * Canonical syntax- and parser-free schema & validator frontend (`Type.*`, `TypeCompiler`,
 * symbolic `Expr` / `tpl` / `ctx` / `std`, `Assert`, `When`, `Diagnostic`, Standard Schema v1)
 * backed cleanly by `decl-ir/v1` and cached `CompiledModel`.
 *
 * Imports zero parser or WASM modules (`parse.ts` is never imported).
 */
import {
  canonicalFloat,
  IR_VERSION,
  validateIrEnvelope,
  type IrAnnotation,
  type IrArrItem,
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
  coreDiagToSchemaIssue,
  type CoreDiagnostic,
  type CoreInput,
  type CoreValue,
  type DependencyQueryOptions,
  type RuntimeDependencyTrace,
  type SchemaIssue,
  type StaticDependencyGraph,
  type StripRootSpec,
} from './core-model.ts';
import {
  dotSpellable,
  leafRecs,
  mapKey,
  cmpPath,
  parsePath,
  pathStr,
  readJson,
  segText,
  type RT,
  type Seg,
} from './semantics.ts';
import type { Expr as AstExpr, MemberAst, TemplateParts } from './ast.ts';
import { subsumes } from './subsume.ts';

export type { SchemaIssue };

// ---------------- symbols & core schema descriptors ----------------

export const SchemaKind: unique symbol = Symbol('decl.schema');
export const SchemaExprKind: unique symbol = Symbol('decl.expr');
export const DiagDefKind: unique symbol = Symbol('decl.diag');

export type RefPath<Target = string> = string & {
  readonly __declRefTarget?: Target;
};

export type QuantityValue = {
  value: number;
  unit: string;
};

export type HostKindTag =
  | 'string'
  | 'int'
  | 'uint'
  | 'bigint'
  | 'float'
  | 'bool'
  | 'null'
  | 'lit'
  | 'range'
  | 'pattern'
  | 'array'
  | 'map'
  | 'object'
  | 'union'
  | 'isect'
  | 'nullable'
  | 'optional'
  | 'default'
  | 'ref'
  | 'reftype'
  | 'quantity'
  | 'refine';

export type SchemaMeta<Name extends string = string> = {
  kind: HostKindTag;
  name?: Name;
  description?: string;
  deprecated?: boolean;
  optional?: boolean;
  hasDefault?: boolean;
  defaultRaw?: unknown;
  litVal?: unknown;
  bigint?: boolean;
  intBounded?: boolean;
  uintFlag?: boolean;
  floatFlag?: boolean;
  nullableInner?: TSchema<any, any, any>;
  elemSchema?: TSchema<any, any, any>;
  keySchema?: TSchema<any, any, any>;
  valSchema?: TSchema<any, any, any>;
  propSchemas?: Record<string, TSchema<any, any, any>>;
  derivedTypes?: Record<string, TSchema<any, any, any>>;
  hiddenNames?: Set<string>;
  arms?: TSchema<any, any, any>[];
  refTarget?: TSchema<any, any, any>;
  refTargetName?: string;
  innerSchema?: TSchema<any, any, any>;
  additionalProperties?: boolean;
  rulesBuilder?: ($: any) => ObjectRulesSpec;
  diagRefs?: DiagnosticDef<any>[];
  refineName?: string;
};

export type TSchema<
  In = unknown,
  Out = In,
  Name extends string = string,
  Opt extends boolean = boolean,
> = {
  readonly [SchemaKind]: true;
  readonly ir: IrType;
  readonly meta: SchemaMeta<Name>;
  readonly annotations?: IrAnnotation[];
  readonly __in?: In;
  readonly __out?: Out;
  readonly __opt?: Opt;
};

type OptionalKeys<P extends Record<string, TSchema<any, any, any>>> = {
  [K in keyof P]: P[K] extends TSchema<infer In, any, any, any>
    ? undefined extends In
      ? K
      : never
    : never;
}[keyof P];

type RequiredKeys<P extends Record<string, TSchema<any, any, any>>> = Exclude<
  keyof P,
  OptionalKeys<P>
>;

type ObjectInputFromProps<P extends Record<string, TSchema<any, any, any>>> = {
  [K in RequiredKeys<P>]: StaticInput<P[K]>;
} & {
  [K in OptionalKeys<P>]?: StaticInput<P[K]>;
};

type OptionalOutKeys<P extends Record<string, TSchema<any, any, any>>> = {
  [K in keyof P]: true extends P[K]['__opt'] ? (false extends P[K]['__opt'] ? never : K) : never;
}[keyof P];

type RequiredOutKeys<P extends Record<string, TSchema<any, any, any>>> = Exclude<
  keyof P,
  OptionalOutKeys<P>
>;

type ObjectOutFromProps<P extends Record<string, TSchema<any, any, any>>> = {
  [K in RequiredOutKeys<P>]: Static<P[K]>;
} & {
  [K in OptionalOutKeys<P>]?: Static<P[K]>;
};

export type Static<S> = S extends TSchema<any, infer Out, any, any> ? Out : never;

export type StaticInput<S> = S extends TSchema<infer In, any, any, any> ? In : never;

type DerivedEntryType<V> = V extends readonly [infer S, any]
  ? Static<S>
  : V extends SchemaExpr<infer T>
    ? T
    : unknown;

type DerivedOut<R> = R extends { derived?: infer D }
  ? D extends Record<string, any>
    ? { readonly [K in keyof D]: DerivedEntryType<D[K]> }
    : unknown
  : unknown;

type Flatten<T> = { [K in keyof T]: T[K] } & {};

// ---------------- deterministic binder counter & error ----------------

let binderDepth = 0;

function withBinder(
  asName: string | undefined,
  fn: (name: string) => IrExpr,
): {
  param: string;
  body: IrExpr;
} {
  const param = asName ?? `_v${binderDepth}`;
  binderDepth++;
  try {
    return { param, body: fn(param) };
  } finally {
    binderDepth--;
  }
}

export class SchemaError extends Error {
  readonly issues: SchemaIssue[];
  constructor(issues: SchemaIssue[], message?: string) {
    super(
      message ??
        (issues[0]
          ? `${issues[0].decl_path || '$'}: ${issues[0].message}`
          : 'schema validation failed'),
    );
    this.name = 'SchemaError';
    this.issues = issues;
  }
}

// ---------------- symbolic portable expressions (Tiers 0–2) ----------------

export type ExprLike<T = unknown> =
  SchemaExpr<T> | IrExpr | bigint | number | string | boolean | null;

function isIrExprObj(v: unknown): v is IrExpr {
  return (
    v !== null &&
    typeof v === 'object' &&
    !(SchemaExprKind in v) &&
    !(SchemaKind in v) &&
    typeof (v as { e?: unknown }).e === 'string'
  );
}

function liftScalarIr(v: bigint | number | boolean | string | null, floatHint?: boolean): IrScalar {
  if (v === null) return { k: 'null' };
  if (typeof v === 'boolean') return { k: 'bool', v };
  if (typeof v === 'bigint') return { k: 'int', v: v.toString() };
  if (typeof v === 'string') return { k: 'string', v };
  if (floatHint) return { k: 'float', v: canonicalFloat(v) };
  if (Number.isInteger(v) && Number.isSafeInteger(v)) return { k: 'int', v: String(v) };
  return { k: 'float', v: canonicalFloat(v) };
}

export function liftLiteralToIr(val: unknown, floatHint?: boolean): IrExpr {
  if (val instanceof SchemaExpr) return val.ir;
  if (isIrExprObj(val)) return val;
  if (
    val === null ||
    typeof val === 'boolean' ||
    typeof val === 'bigint' ||
    typeof val === 'number' ||
    typeof val === 'string'
  ) {
    return { e: 'lit', value: liftScalarIr(val, floatHint) };
  }
  if (Array.isArray(val)) {
    return {
      e: 'arr',
      items: val.map((item) => ({ spread: false, expr: toIrExpr(item) })),
    };
  }
  if (typeof val === 'object') {
    return {
      e: 'obj',
      entries: Object.entries(val as Record<string, unknown>)
        .filter(([, v]) => v !== undefined)
        .map(([key, v]) => ({ kind: 'kv' as const, key, val: toIrExpr(v) })),
    };
  }
  throw new Error(`cannot lift value of type ${typeof val} into IrExpr`);
}

export function toIrExpr(val: unknown, floatHint?: boolean): IrExpr {
  if (val instanceof SchemaExpr) return val.ir;
  if (isIrExprObj(val)) return val;
  return liftLiteralToIr(val, floatHint);
}

function schemaRefName(target: TSchema<any, any, any> | string): string {
  if (typeof target === 'string') return target;
  if (target.meta.name) return target.meta.name;
  if (target.ir.k === 'named') return target.ir.name;
  throw new Error('target schema must carry a type name');
}

export type CompClauseSpec = {
  iter: ExprLike<any[]>;
  where?: ExprLike<boolean>[] | ((item: SchemaExpr<any>) => ExprLike<boolean>);
  as?: string;
};

export type MatchArmSpec<Out = unknown> = {
  type?: TSchema<any, any, any> | string;
  as?: string;
  body: (v: SchemaExpr<any>) => ExprLike<Out>;
  refs?: TSchema<any, any, any>[];
};

export type SpreadItem<T = unknown> = {
  readonly __spread: true;
  readonly expr: SchemaExpr<T>;
};

export class SchemaExpr<T = unknown> {
  readonly [SchemaExprKind] = true as const;
  readonly ir: IrExpr;
  readonly refs: TSchema<any, any, any>[];
  readonly __type?: T;

  constructor(ir: IrExpr, refs: TSchema<any, any, any>[] = []) {
    this.ir = ir;
    this.refs = refs;
  }

  private bin(op: string, rhs: ExprLike<any>): SchemaExpr<any> {
    const r = toIrExpr(rhs);
    const rRefs = rhs instanceof SchemaExpr ? rhs.refs : [];
    return new SchemaExpr({ e: 'bin', op, l: this.ir, r }, [...this.refs, ...rRefs]);
  }

  eq(rhs: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('==', rhs);
  }
  ne(rhs: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('!=', rhs);
  }
  lt(rhs: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('<', rhs);
  }
  le(rhs: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('<=', rhs);
  }
  gt(rhs: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('>', rhs);
  }
  ge(rhs: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('>=', rhs);
  }
  add(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('+', rhs);
  }
  sub(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('-', rhs);
  }
  mul(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('*', rhs);
  }
  div(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('/', rhs);
  }
  mod(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('%', rhs);
  }
  bitAnd(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('&', rhs);
  }
  bitOr(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('|', rhs);
  }
  bitXor(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('^', rhs);
  }
  shl(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('<<', rhs);
  }
  shr(rhs: ExprLike<any>): SchemaExpr<any> {
    return this.bin('>>', rhs);
  }
  and(rhs: ExprLike<boolean>): SchemaExpr<boolean> {
    return this.bin('&&', rhs);
  }
  or(rhs: ExprLike<boolean>): SchemaExpr<boolean> {
    return this.bin('||', rhs);
  }
  coalesce<U>(rhs: ExprLike<U>): SchemaExpr<NonNullable<T> | U> {
    return this.bin('??', rhs);
  }
  has(key: string): SchemaExpr<boolean> {
    return this.bin('has', { e: 'lit', value: { k: 'string', v: key } });
  }
  in(container: ExprLike<any>): SchemaExpr<boolean> {
    return this.bin('in', container);
  }
  matches(pattern: string | SchemaExpr<any>): SchemaExpr<boolean> {
    const pIr: IrExpr = pattern instanceof SchemaExpr ? pattern.ir : { e: 'pattern', re: pattern };
    const pRefs = pattern instanceof SchemaExpr ? pattern.refs : [];
    return new SchemaExpr({ e: 'bin', op: 'matches', l: this.ir, r: pIr }, [
      ...this.refs,
      ...pRefs,
    ]);
  }
  not(): SchemaExpr<boolean> {
    return new SchemaExpr({ e: 'un', op: '!', x: this.ir }, this.refs);
  }
  neg(): SchemaExpr<any> {
    return new SchemaExpr({ e: 'un', op: '-', x: this.ir }, this.refs);
  }
  bitNot(): SchemaExpr<any> {
    return new SchemaExpr({ e: 'un', op: '~', x: this.ir }, this.refs);
  }

  prop<K extends string>(name: K): SchemaExpr<any> {
    return new SchemaExpr({ e: 'member', x: this.ir, name, safe: false }, this.refs);
  }
  optProp<K extends string>(name: K): SchemaExpr<any> {
    return new SchemaExpr({ e: 'member', x: this.ir, name, safe: true }, this.refs);
  }
  at(idx: ExprLike<number | bigint | string>): SchemaExpr<any> {
    const iRefs = idx instanceof SchemaExpr ? idx.refs : [];
    return new SchemaExpr({ e: 'index', x: this.ir, i: toIrExpr(idx) }, [...this.refs, ...iRefs]);
  }
  with(patch: Record<string, ExprLike<any>> | SchemaExpr<any>): SchemaExpr<T> {
    const pIr: IrExpr = patch instanceof SchemaExpr ? patch.ir : toObjIr(patch);
    const pRefs: TSchema<any, any, any>[] =
      patch instanceof SchemaExpr ? patch.refs : collectRefsFromEntries(patch);
    return new SchemaExpr({ e: 'with', base: this.ir, patch: pIr }, [...this.refs, ...pRefs]);
  }
  ifThenElse<A, B>(thenExpr: ExprLike<A>, elseExpr: ExprLike<B>): SchemaExpr<A | B> {
    return Expr.if(this as unknown as SchemaExpr<boolean>, thenExpr, elseExpr);
  }

  select<Elem = unknown, Out = unknown>(
    project: (item: SchemaExpr<Elem>) => ExprLike<Out>,
    options?: { where?: (item: SchemaExpr<Elem>) => ExprLike<boolean>; as?: string },
  ): SchemaExpr<Out[]> {
    const extraRefs: TSchema<any, any, any>[] = [...this.refs];
    let headIr: IrExpr = { e: 'lit', value: { k: 'null' } };
    const filters: IrExpr[] = [];
    const { param } = withBinder(options?.as, (v) => {
      const sym = new SchemaExpr<Elem>({ e: 'name', name: v });
      if (options?.where) {
        const wRes = options.where(sym);
        if (wRes instanceof SchemaExpr) extraRefs.push(...wRes.refs);
        filters.push(toIrExpr(wRes));
      }
      const pRes = project(sym);
      if (pRes instanceof SchemaExpr) extraRefs.push(...pRes.refs);
      headIr = toIrExpr(pRes);
      return headIr;
    });
    return new SchemaExpr(
      { e: 'comp', head: headIr, clauses: [{ v: param, iter: this.ir, filters }] },
      extraRefs,
    );
  }

  toMap<Elem = unknown, V = unknown>(
    keyFn: (item: SchemaExpr<Elem>) => ExprLike<string>,
    valFn: (item: SchemaExpr<Elem>) => ExprLike<V>,
    options?: { where?: (item: SchemaExpr<Elem>) => ExprLike<boolean>; as?: string },
  ): SchemaExpr<Record<string, V>> {
    const extraRefs: TSchema<any, any, any>[] = [...this.refs];
    let keyIr: IrExpr = { e: 'lit', value: { k: 'string', v: '' } };
    let valIr: IrExpr = { e: 'lit', value: { k: 'null' } };
    const filters: IrExpr[] = [];
    const { param } = withBinder(options?.as, (v) => {
      const sym = new SchemaExpr<Elem>({ e: 'name', name: v });
      if (options?.where) {
        const wRes = options.where(sym);
        if (wRes instanceof SchemaExpr) extraRefs.push(...wRes.refs);
        filters.push(toIrExpr(wRes));
      }
      const kRes = keyFn(sym);
      const vRes = valFn(sym);
      if (kRes instanceof SchemaExpr) extraRefs.push(...kRes.refs);
      if (vRes instanceof SchemaExpr) extraRefs.push(...vRes.refs);
      keyIr = toIrExpr(kRes);
      valIr = toIrExpr(vRes);
      return valIr;
    });
    return new SchemaExpr(
      { e: 'mapcomp', key: keyIr, val: valIr, clauses: [{ v: param, iter: this.ir, filters }] },
      extraRefs,
    );
  }

  concat<Elem = unknown>(items: ExprLike<Elem>[] | ExprLike<Elem[]>): SchemaExpr<Elem[]> {
    const refs: TSchema<any, any, any>[] = [...this.refs];
    if (Array.isArray(items)) {
      const irItems: IrArrItem[] = [{ spread: true, expr: this.ir }];
      for (const it of items) {
        collectRefsFromValue(it, refs);
        irItems.push({ spread: false, expr: toIrExpr(it) });
      }
      return new SchemaExpr({ e: 'arr', items: irItems }, refs);
    }
    collectRefsFromValue(items, refs);
    return new SchemaExpr(
      {
        e: 'arr',
        items: [
          { spread: true, expr: this.ir },
          { spread: true, expr: toIrExpr(items) },
        ],
      },
      refs,
    );
  }
}

function collectRefsFromValue(val: unknown, out: TSchema<any, any, any>[]): void {
  if (val instanceof SchemaExpr) {
    out.push(...val.refs);
    return;
  }
  if (Array.isArray(val)) {
    for (const item of val) collectRefsFromValue(item, out);
    return;
  }
  if (val && typeof val === 'object' && !(SchemaKind in val) && !isIrExprObj(val)) {
    for (const v of Object.values(val as Record<string, unknown>)) {
      collectRefsFromValue(v, out);
    }
  }
}

function collectRefsFromEntries(entries: Record<string, ExprLike<any>>): TSchema<any, any, any>[] {
  const out: TSchema<any, any, any>[] = [];
  for (const v of Object.values(entries)) collectRefsFromValue(v, out);
  return out;
}

function toObjIr(entries: Record<string, ExprLike<any>>, spreads: SpreadItem<any>[] = []): IrExpr {
  const list: IrObjEntry[] = [];
  for (const s of spreads) list.push({ kind: 'spread', expr: s.expr.ir });
  for (const [key, v] of Object.entries(entries)) {
    if (v !== undefined) list.push({ kind: 'kv', key, val: toIrExpr(v) });
  }
  return { e: 'obj', entries: list };
}

function stdMember(ns: string, fnName: string): IrExpr {
  return { e: 'member', x: { e: 'member', x: { e: 'name', name: 'std' }, name: ns }, name: fnName };
}

function stdCall(ns: string, fnName: string, args: ExprLike<any>[]): SchemaExpr<any> {
  const refs: TSchema<any, any, any>[] = [];
  const irArgs = args.map((a) => {
    if (a instanceof SchemaExpr) refs.push(...a.refs);
    return toIrExpr(a);
  });
  return new SchemaExpr({ e: 'call', fn: stdMember(ns, fnName), args: irArgs }, refs);
}

function lambda1(fn: (item: SchemaExpr<any>) => ExprLike<any>, asName?: string): SchemaExpr<any> {
  const refs: TSchema<any, any, any>[] = [];
  const { param, body } = withBinder(asName, (v) => {
    const res = fn(new SchemaExpr({ e: 'name', name: v }));
    if (res instanceof SchemaExpr) refs.push(...res.refs);
    return toIrExpr(res);
  });
  return new SchemaExpr({ e: 'lambda', params: [param], body }, refs);
}

function lambda2(
  fn: (acc: SchemaExpr<any>, item: SchemaExpr<any>) => ExprLike<any>,
): SchemaExpr<any> {
  const refs: TSchema<any, any, any>[] = [];
  const p1 = `_v${binderDepth}`;
  const p2 = `_v${binderDepth + 1}`;
  binderDepth += 2;
  let body: IrExpr;
  try {
    const res = fn(
      new SchemaExpr({ e: 'name', name: p1 }),
      new SchemaExpr({ e: 'name', name: p2 }),
    );
    if (res instanceof SchemaExpr) refs.push(...res.refs);
    body = toIrExpr(res);
  } finally {
    binderDepth -= 2;
  }
  return new SchemaExpr({ e: 'lambda', params: [p1, p2], body }, refs);
}

export const Expr = {
  lit: (val: bigint | number | boolean | string | null): SchemaExpr<any> =>
    new SchemaExpr({ e: 'lit', value: liftScalarIr(val) }),
  int: (val: bigint | number): SchemaExpr<number> =>
    new SchemaExpr({ e: 'lit', value: { k: 'int', v: BigInt(val).toString() } }),
  float: (val: number): SchemaExpr<number> => {
    if (!Number.isFinite(val)) throw new Error('non-finite Expr.float literal');
    return new SchemaExpr({ e: 'lit', value: { k: 'float', v: canonicalFloat(val) } });
  },
  str: (val: string): SchemaExpr<string> =>
    new SchemaExpr({ e: 'lit', value: { k: 'string', v: val } }),
  bool: (val: boolean): SchemaExpr<boolean> =>
    new SchemaExpr({ e: 'lit', value: { k: 'bool', v: val } }),
  null: (): SchemaExpr<null> => new SchemaExpr({ e: 'lit', value: { k: 'null' } }),
  name: (ident: string): SchemaExpr<any> => new SchemaExpr({ e: 'name', name: ident }),
  qty: (num: number, unit: string): SchemaExpr<QuantityValue> => {
    if (!Number.isFinite(num)) throw new Error('non-finite quantity magnitude');
    return new SchemaExpr({ e: 'quantity', num: canonicalFloat(num), unit });
  },
  pattern: (re: string): SchemaExpr<any> => new SchemaExpr({ e: 'pattern', re }),
  range: (
    lo: ExprLike<number | bigint>,
    hi: ExprLike<number | bigint>,
    options?: { excl?: boolean },
  ): SchemaExpr<any> => {
    const refs = [
      ...(lo instanceof SchemaExpr ? lo.refs : []),
      ...(hi instanceof SchemaExpr ? hi.refs : []),
    ];
    return new SchemaExpr(
      { e: 'bin', op: options?.excl ? '..<' : '..', l: toIrExpr(lo), r: toIrExpr(hi) },
      refs,
    );
  },
  if: <T, F>(
    cond: ExprLike<boolean>,
    tBranch: ExprLike<T>,
    fBranch: ExprLike<F>,
  ): SchemaExpr<T | F> => {
    const refs = [
      ...(cond instanceof SchemaExpr ? cond.refs : []),
      ...(tBranch instanceof SchemaExpr ? tBranch.refs : []),
      ...(fBranch instanceof SchemaExpr ? fBranch.refs : []),
    ];
    return new SchemaExpr(
      { e: 'if', c: toIrExpr(cond), t: toIrExpr(tBranch), f: toIrExpr(fBranch) },
      refs,
    );
  },
  not: (x: ExprLike<boolean>): SchemaExpr<boolean> => {
    const refs: TSchema<any, any, any>[] = [];
    collectRefsFromValue(x, refs);
    return new SchemaExpr({ e: 'un', op: '!', x: toIrExpr(x) }, refs);
  },
  in: (item: ExprLike<any>, container: ExprLike<any>): SchemaExpr<boolean> => {
    const refs: TSchema<any, any, any>[] = [];
    collectRefsFromValue(item, refs);
    collectRefsFromValue(container, refs);
    return new SchemaExpr({ e: 'bin', op: 'in', l: toIrExpr(item), r: toIrExpr(container) }, refs);
  },
  with: <T>(
    base: ExprLike<T>,
    patch: Record<string, ExprLike<any>> | SchemaExpr<any>,
  ): SchemaExpr<T> => {
    const baseExpr = base instanceof SchemaExpr ? base : new SchemaExpr<T>(toIrExpr(base));
    return baseExpr.with(patch);
  },
  spread: <T>(expr: ExprLike<T>): SpreadItem<T> => ({
    __spread: true,
    expr: expr instanceof SchemaExpr ? expr : new SchemaExpr(toIrExpr(expr)),
  }),
  obj: (
    entries: Record<string, ExprLike<any>>,
    spreads: SpreadItem<any>[] = [],
  ): SchemaExpr<Record<string, any>> => {
    const refs = [...collectRefsFromEntries(entries), ...spreads.flatMap((s) => s.expr.refs)];
    return new SchemaExpr(toObjIr(entries, spreads), refs);
  },
  arr: (items: (ExprLike<any> | SpreadItem<any>)[]): SchemaExpr<any[]> => {
    const refs: TSchema<any, any, any>[] = [];
    const irItems = items.map((it) => {
      if (it && typeof it === 'object' && '__spread' in it) {
        refs.push(...it.expr.refs);
        return { spread: true, expr: it.expr.ir };
      }
      if (it instanceof SchemaExpr) refs.push(...it.refs);
      return { spread: false, expr: toIrExpr(it) };
    });
    return new SchemaExpr({ e: 'arr', items: irItems }, refs);
  },
  comp: <Out = unknown>(
    clauses: {
      iter: ExprLike<any[]>;
      as?: string;
      where?: (item: SchemaExpr<any>) => ExprLike<boolean>;
    }[],
    headFn: (...vars: SchemaExpr<any>[]) => ExprLike<Out>,
  ): SchemaExpr<Out[]> => {
    const refs: TSchema<any, any, any>[] = [];
    const syms: SchemaExpr<any>[] = [];
    const irClauses: IrForClause[] = [];
    const added = clauses.length;
    try {
      for (const cl of clauses) {
        if (cl.iter instanceof SchemaExpr) refs.push(...cl.iter.refs);
        const vName = cl.as ?? `_v${binderDepth}`;
        binderDepth++;
        const sym = new SchemaExpr({ e: 'name', name: vName });
        syms.push(sym);
        const filters: IrExpr[] = [];
        if (cl.where) {
          const wRes = cl.where(sym);
          if (wRes instanceof SchemaExpr) refs.push(...wRes.refs);
          filters.push(toIrExpr(wRes));
        }
        irClauses.push({ v: vName, iter: toIrExpr(cl.iter), filters });
      }
      const headRes = headFn(...syms);
      if (headRes instanceof SchemaExpr) refs.push(...headRes.refs);
      return new SchemaExpr({ e: 'comp', head: toIrExpr(headRes), clauses: irClauses }, refs);
    } finally {
      binderDepth -= added;
    }
  },
  mapComp: <V = unknown>(
    clauses: {
      iter: ExprLike<any[]>;
      as?: string;
      where?: (item: SchemaExpr<any>) => ExprLike<boolean>;
    }[],
    keyFn: (...vars: SchemaExpr<any>[]) => ExprLike<string>,
    valFn: (...vars: SchemaExpr<any>[]) => ExprLike<V>,
  ): SchemaExpr<Record<string, V>> => {
    const refs: TSchema<any, any, any>[] = [];
    const syms: SchemaExpr<any>[] = [];
    const irClauses: IrForClause[] = [];
    const added = clauses.length;
    try {
      for (const cl of clauses) {
        if (cl.iter instanceof SchemaExpr) refs.push(...cl.iter.refs);
        const vName = cl.as ?? `_v${binderDepth}`;
        binderDepth++;
        const sym = new SchemaExpr({ e: 'name', name: vName });
        syms.push(sym);
        const filters: IrExpr[] = [];
        if (cl.where) {
          const wRes = cl.where(sym);
          if (wRes instanceof SchemaExpr) refs.push(...wRes.refs);
          filters.push(toIrExpr(wRes));
        }
        irClauses.push({ v: vName, iter: toIrExpr(cl.iter), filters });
      }
      const kRes = keyFn(...syms);
      const vRes = valFn(...syms);
      if (kRes instanceof SchemaExpr) refs.push(...kRes.refs);
      if (vRes instanceof SchemaExpr) refs.push(...vRes.refs);
      return new SchemaExpr(
        { e: 'mapcomp', key: toIrExpr(kRes), val: toIrExpr(vRes), clauses: irClauses },
        refs,
      );
    } finally {
      binderDepth -= added;
    }
  },
  arm: <T, Out = unknown>(
    typeSchema: TSchema<any, T, any> | string,
    bodyFn: (val: SchemaExpr<T>) => ExprLike<Out>,
    options?: { as?: string },
  ): MatchArmSpec<Out> => ({
    type: typeSchema,
    as: options?.as,
    body: bodyFn,
    refs: typeof typeSchema === 'string' ? [] : [typeSchema],
  }),
  otherwise: <Out = unknown>(
    bodyFn: (val: SchemaExpr<any>) => ExprLike<Out>,
    options?: { as?: string },
  ): MatchArmSpec<Out> => ({
    as: options?.as,
    body: bodyFn,
  }),
  match: <Out = unknown>(subject: ExprLike<any>, arms: MatchArmSpec<Out>[]): SchemaExpr<Out> => {
    const refs: TSchema<any, any, any>[] = subject instanceof SchemaExpr ? [...subject.refs] : [];
    const irArms: IrMatchArm[] = arms.map((arm) => {
      if (arm.refs) refs.push(...arm.refs);
      let bodyIr: IrExpr = { e: 'lit', value: { k: 'null' } };
      const { param } = withBinder(arm.as, (v) => {
        const res = arm.body(new SchemaExpr({ e: 'name', name: v }));
        if (res instanceof SchemaExpr) refs.push(...res.refs);
        bodyIr = toIrExpr(res);
        return bodyIr;
      });
      const armType: IrType | undefined =
        arm.type === undefined
          ? undefined
          : typeof arm.type === 'string'
            ? { k: 'named', name: arm.type, args: [] }
            : arm.type.meta.name
              ? { k: 'named', name: arm.type.meta.name, args: [] }
              : arm.type.ir;
      return armType ? { v: param, type: armType, body: bodyIr } : { v: param, body: bodyIr };
    });
    return new SchemaExpr({ e: 'match', subject: toIrExpr(subject), arms: irArms }, refs);
  },
  lambda: (
    fn: (item: SchemaExpr<any>) => ExprLike<any>,
    options?: { as?: string },
  ): SchemaExpr<any> => lambda1(fn, options?.as),
  call: (fn: ExprLike<any>, ...args: ExprLike<any>[]): SchemaExpr<any> => {
    const refs = [
      ...(fn instanceof SchemaExpr ? fn.refs : []),
      ...args.flatMap((a) => (a instanceof SchemaExpr ? a.refs : [])),
    ];
    return new SchemaExpr(
      { e: 'call', fn: toIrExpr(fn), args: args.map((a) => toIrExpr(a)) },
      refs,
    );
  },
  fromIr: <T = unknown>(ir: IrExpr): SchemaExpr<T> => new SchemaExpr<T>(ir),
};

export function tpl(strings: TemplateStringsArray, ...exprs: ExprLike<any>[]): SchemaExpr<string> {
  const parts: IrTemplatePart[] = [];
  const refs: TSchema<any, any, any>[] = [];
  for (let i = 0; i < strings.length; i++) {
    const s = strings[i];
    if (s.length > 0) parts.push({ k: 'text', v: s });
    if (i < exprs.length) {
      const ex = exprs[i];
      if (ex instanceof SchemaExpr) refs.push(...ex.refs);
      parts.push({ k: 'expr', expr: toIrExpr(ex) });
    }
  }
  return new SchemaExpr<string>({ e: 'template', parts }, refs);
}

export const ctx = {
  this: new SchemaExpr<any>({ e: 'ctx', name: '$this' }),
  parent: new SchemaExpr<any>({ e: 'ctx', name: '$parent' }),
  root: new SchemaExpr<any>({ e: 'ctx', name: '$root' }),
  key: new SchemaExpr<string>({ e: 'ctx', name: '$key' }),
  path: new SchemaExpr<string>({ e: 'ctx', name: '$path' }),
  referrers: (targetType: TSchema<any, any, any> | string, member: string): SchemaExpr<any[]> =>
    new SchemaExpr(
      { e: 'referrers', type: schemaRefName(targetType), member },
      typeof targetType === 'string' ? [] : [targetType],
    ),
};

export const std = {
  int: {
    of: (x: ExprLike<number>): SchemaExpr<number> => stdCall('int', 'of', [x]),
    at_least: (n: bigint | number): SchemaExpr<any> => stdCall('int', 'at_least', [Expr.int(n)]),
    at_most: (n: bigint | number): SchemaExpr<any> => stdCall('int', 'at_most', [Expr.int(n)]),
  },
  float: {
    of: (x: ExprLike<number | bigint>): SchemaExpr<number> => stdCall('float', 'of', [x]),
  },
  string: {
    length: (s: ExprLike<string>): SchemaExpr<number> => stdCall('string', 'length', [s]),
    of: (x: ExprLike<any>): SchemaExpr<string> => stdCall('string', 'of', [x]),
    join: (arr: ExprLike<string[]>, sep: ExprLike<string>): SchemaExpr<string> =>
      stdCall('string', 'join', [arr, sep]),
    starts_with: (s: ExprLike<string>, prefix: ExprLike<string>): SchemaExpr<boolean> =>
      stdCall('string', 'starts_with', [s, prefix]),
    ends_with: (s: ExprLike<string>, suffix: ExprLike<string>): SchemaExpr<boolean> =>
      stdCall('string', 'ends_with', [s, suffix]),
    contains: (s: ExprLike<string>, sub: ExprLike<string>): SchemaExpr<boolean> =>
      stdCall('string', 'contains', [s, sub]),
    split: (s: ExprLike<string>, sep: ExprLike<string>): SchemaExpr<string[]> =>
      stdCall('string', 'split', [s, sep]),
  },
  array: {
    count: (arr: ExprLike<any[]>): SchemaExpr<number> => stdCall('array', 'count', [arr]),
    all: <Item = unknown>(
      arr: ExprLike<Item[]>,
      fn: (item: SchemaExpr<Item>) => ExprLike<boolean>,
      options?: { as?: string },
    ): SchemaExpr<boolean> => stdCall('array', 'all', [arr, lambda1(fn, options?.as)]),
    any: <Item = unknown>(
      arr: ExprLike<Item[]>,
      fn: (item: SchemaExpr<Item>) => ExprLike<boolean>,
      options?: { as?: string },
    ): SchemaExpr<boolean> => stdCall('array', 'any', [arr, lambda1(fn, options?.as)]),
    filter: <Item = unknown>(
      arr: ExprLike<Item[]>,
      fn: (item: SchemaExpr<Item>) => ExprLike<boolean>,
      options?: { as?: string },
    ): SchemaExpr<Item[]> => stdCall('array', 'filter', [arr, lambda1(fn, options?.as)]),
    all_distinct: (arr: ExprLike<any[]>): SchemaExpr<boolean> =>
      stdCall('array', 'all_distinct', [arr]),
    sum: (arr: ExprLike<number[]>): SchemaExpr<number> => stdCall('array', 'sum', [arr]),
    fold: <Item = unknown, Acc = unknown>(
      arr: ExprLike<Item[]>,
      init: ExprLike<Acc>,
      fn: (acc: SchemaExpr<Acc>, item: SchemaExpr<Item>) => ExprLike<Acc>,
    ): SchemaExpr<Acc> => stdCall('array', 'fold', [arr, init, lambda2(fn)]),
    sort: <Item = unknown>(arr: ExprLike<Item[]>): SchemaExpr<Item[]> =>
      stdCall('array', 'sort', [arr]),
    sort_by: <Item = unknown>(
      arr: ExprLike<Item[]>,
      fn: (item: SchemaExpr<Item>) => ExprLike<any>,
      options?: { as?: string },
    ): SchemaExpr<Item[]> => stdCall('array', 'sort_by', [arr, lambda1(fn, options?.as)]),
    sortBy: <Item = unknown>(
      arr: ExprLike<Item[]>,
      fn: (item: SchemaExpr<Item>) => ExprLike<any>,
      options?: { as?: string },
    ): SchemaExpr<Item[]> => stdCall('array', 'sort_by', [arr, lambda1(fn, options?.as)]),
    unique: <Item = unknown>(arr: ExprLike<Item[]>): SchemaExpr<Item[]> =>
      stdCall('array', 'unique', [arr]),
    reverse: <Item = unknown>(arr: ExprLike<Item[]>): SchemaExpr<Item[]> =>
      stdCall('array', 'reverse', [arr]),
  },
  map: {
    keys: (mapVal: ExprLike<Record<string, any>>): SchemaExpr<string[]> =>
      stdCall('map', 'keys', [mapVal]),
    values: <V = unknown>(mapVal: ExprLike<Record<string, V>>): SchemaExpr<V[]> =>
      stdCall('map', 'values', [mapVal]),
    entries: <V = unknown>(
      mapVal: ExprLike<Record<string, V>>,
    ): SchemaExpr<{ key: string; value: V }[]> => stdCall('map', 'entries', [mapVal]),
  },
  math: {
    abs: (x: ExprLike<number>): SchemaExpr<number> => stdCall('math', 'abs', [x]),
    min: (a: ExprLike<number>, b: ExprLike<number>): SchemaExpr<number> =>
      stdCall('math', 'min', [a, b]),
    max: (a: ExprLike<number>, b: ExprLike<number>): SchemaExpr<number> =>
      stdCall('math', 'max', [a, b]),
    clog2: (n: ExprLike<number>): SchemaExpr<number> => stdCall('math', 'clog2', [n]),
    floor: (x: ExprLike<number>): SchemaExpr<number> => stdCall('math', 'floor', [x]),
    ceil: (x: ExprLike<number>): SchemaExpr<number> => stdCall('math', 'ceil', [x]),
    round: (x: ExprLike<number>): SchemaExpr<number> => stdCall('math', 'round', [x]),
  },
  object: {
    merge: (a: ExprLike<Record<string, any>>, b: ExprLike<Record<string, any>>): SchemaExpr<any> =>
      stdCall('object', 'merge', [a, b]),
  },
  ref: {
    path: (r: ExprLike<RefPath<any>>): SchemaExpr<string> => stdCall('ref', 'path', [r]),
  },
};

// ---------------- Diagnostics, Assert, When ----------------

export type DiagnosticParamSpec = {
  name: string;
  type: TSchema<any, any, any>;
};

export type DiagnosticCallTail = {
  readonly kind: 'diag_call';
  readonly def: DiagnosticDef<any>;
  readonly args: SchemaExpr<any>[];
};

export type DiagnosticDef<P extends readonly DiagnosticParamSpec[] = DiagnosticParamSpec[]> = ((
  ...args: { [K in keyof P]: ExprLike<any> }
) => DiagnosticCallTail) & {
  readonly [DiagDefKind]: true;
  readonly diagName: string;
  readonly params: P;
  readonly severity: IrSeverity;
  readonly template: IrTemplatePart[];
  readonly refs: TSchema<any, any, any>[];
};

export function Diagnostic<const P extends readonly DiagnosticParamSpec[]>(
  name: string,
  params: P,
  options: {
    severity: IrSeverity;
    message: (paramsObj: {
      [K in P[number] as K['name']]: SchemaExpr<Static<K['type']>>;
    }) => SchemaExpr<string>;
  },
): DiagnosticDef<P> {
  const paramMap: Record<string, SchemaExpr<any>> = {};
  for (const p of params) paramMap[p.name] = new SchemaExpr({ e: 'name', name: p.name });
  const msgExpr = options.message(
    paramMap as { [K in P[number] as K['name']]: SchemaExpr<Static<K['type']>> },
  );
  const template: IrTemplatePart[] =
    msgExpr.ir.e === 'template' ? msgExpr.ir.parts : [{ k: 'expr', expr: msgExpr.ir }];
  const refs = params.map((p) => p.type);
  const fn = ((...args: ExprLike<any>[]) => ({
    kind: 'diag_call' as const,
    def: fn,
    args: args.map((a) => (a instanceof SchemaExpr ? a : new SchemaExpr(toIrExpr(a)))),
  })) as unknown as DiagnosticDef<P>;
  Object.assign(fn, {
    [DiagDefKind]: true,
    diagName: name,
    params,
    severity: options.severity,
    template,
    refs,
  });
  return fn;
}

export const defineDiagnostic = Diagnostic;

export type AssertTailSpec =
  | {
      severity?: IrSeverity;
      message: SchemaExpr<string> | string;
    }
  | {
      diag: DiagnosticCallTail;
    };

export type AssertSpec = {
  readonly kind: 'assert';
  readonly name: string;
  readonly cond: ExprLike<boolean>;
  readonly tail?: IrElseTail;
  readonly diagDef?: DiagnosticDef<any>;
  readonly refs: TSchema<any, any, any>[];
};

export type WhenSpec = {
  readonly kind: 'when';
  readonly cond: ExprLike<boolean>;
  readonly body: (AssertSpec | WhenSpec)[];
  readonly refs: TSchema<any, any, any>[];
};

export function Assert(
  name: string,
  cond: ExprLike<boolean>,
  tailSpec?: AssertTailSpec,
): AssertSpec {
  const refs: TSchema<any, any, any>[] = cond instanceof SchemaExpr ? [...cond.refs] : [];
  let tail: IrElseTail | undefined;
  let diagDef: DiagnosticDef<any> | undefined;
  if (tailSpec && 'diag' in tailSpec) {
    diagDef = tailSpec.diag.def;
    refs.push(...diagDef.refs);
    for (const a of tailSpec.diag.args) refs.push(...a.refs);
    tail = {
      t: 'ref',
      name: diagDef.diagName,
      args: tailSpec.diag.args.map((a) => a.ir),
    };
  } else if (tailSpec && 'message' in tailSpec) {
    const sev: IrSeverity = tailSpec.severity ?? 'error';
    if (typeof tailSpec.message === 'string') {
      tail = { t: 'inline', severity: sev, template: [{ k: 'text', v: tailSpec.message }] };
    } else {
      refs.push(...tailSpec.message.refs);
      const parts: IrTemplatePart[] =
        tailSpec.message.ir.e === 'template'
          ? tailSpec.message.ir.parts
          : [{ k: 'expr', expr: tailSpec.message.ir }];
      tail = { t: 'inline', severity: sev, template: parts };
    }
  }
  return { kind: 'assert', name, cond, tail, diagDef, refs };
}

export function When(cond: ExprLike<boolean>, body: (AssertSpec | WhenSpec)[]): WhenSpec {
  const refs: TSchema<any, any, any>[] = cond instanceof SchemaExpr ? [...cond.refs] : [];
  for (const item of body) refs.push(...item.refs);
  return { kind: 'when', cond, body, refs };
}

// ---------------- Type.* descriptors ----------------

export type BaseOptions = {
  name?: string;
  description?: string;
  deprecated?: boolean;
};

export type ObjectRulesSpec = {
  derived?: Record<string, readonly [TSchema<any, any, any>, ExprLike<any>] | ExprLike<any>>;
  hidden?: Record<string, readonly [TSchema<any, any, any>, ExprLike<any>] | ExprLike<any>>;
  asserts?: AssertSpec[];
  when?: WhenSpec[];
};

export type ObjectOptions = BaseOptions & {
  additionalProperties?: boolean;
};

function makeAnnotations(opts?: BaseOptions): IrAnnotation[] | undefined {
  const out: IrAnnotation[] = [];
  if (opts?.description !== undefined) {
    out.push({ name: 'doc', args: [{ e: 'lit', value: { k: 'string', v: opts.description } }] });
  }
  if (opts?.deprecated) {
    out.push({ name: 'deprecated', args: [] });
  }
  return out.length > 0 ? out : undefined;
}

function makeSchema<In, Out, Name extends string = string, Opt extends boolean = false>(
  ir: IrType,
  meta: SchemaMeta<Name>,
  opts?: BaseOptions,
): TSchema<In, Out, Name, Opt> {
  const annotations = makeAnnotations(opts);
  return {
    [SchemaKind]: true,
    ir,
    meta: {
      ...meta,
      ...(opts?.name !== undefined ? { name: opts.name as Name } : {}),
      ...(opts?.description !== undefined ? { description: opts.description } : {}),
      ...(opts?.deprecated ? { deprecated: true } : {}),
    },
    ...(annotations ? { annotations } : {}),
  };
}

function isFloatBased(schema: TSchema<any, any, any>): boolean {
  if (schema.meta.floatFlag) return true;
  if (schema.meta.innerSchema) return isFloatBased(schema.meta.innerSchema);
  return (
    (schema.ir.k === 'prim' && schema.ir.name === 'float') ||
    (schema.ir.k === 'lit' && schema.ir.value.k === 'float') ||
    (schema.ir.k === 'range' && schema.ir.lo.k === 'float')
  );
}

function isIntBased(schema: TSchema<any, any, any>): boolean {
  if (schema.meta.bigint || schema.meta.intBounded || schema.meta.uintFlag) return true;
  if (schema.meta.innerSchema) return isIntBased(schema.meta.innerSchema);
  return (
    (schema.ir.k === 'prim' && (schema.ir.name === 'int' || schema.ir.name === 'uint')) ||
    (schema.ir.k === 'lit' && schema.ir.value.k === 'int') ||
    (schema.ir.k === 'range' && schema.ir.lo.k === 'int')
  );
}

function numBound(v: bigint | number, isFloat: boolean): { k: 'int' | 'float'; v: string } {
  if (isFloat) return { k: 'float', v: canonicalFloat(Number(v)) };
  return { k: 'int', v: BigInt(v).toString() };
}

function floatPred(op: '>=' | '<=' | '<', limit: number): IrExpr {
  const param = '_v0';
  return {
    e: 'lambda',
    params: [param],
    body: {
      e: 'bin',
      op,
      l: { e: 'name', name: param },
      r: { e: 'lit', value: { k: 'float', v: canonicalFloat(limit) } },
    },
  };
}

function strLenPred(op: '>=' | '<=', bound: number): IrExpr {
  const param = '_v0';
  return {
    e: 'lambda',
    params: [param],
    body: {
      e: 'bin',
      op,
      l: { e: 'call', fn: stdMember('string', 'length'), args: [{ e: 'name', name: param }] },
      r: { e: 'lit', value: { k: 'int', v: BigInt(bound).toString() } },
    },
  };
}

function memberListFromRules(rules: ObjectRulesSpec): {
  members: IrMember[];
  derivedTypes: Record<string, TSchema<any, any, any>>;
  hiddenNames: Set<string>;
  diagRefs: DiagnosticDef<any>[];
} {
  const members: IrMember[] = [];
  const derivedTypes: Record<string, TSchema<any, any, any>> = {};
  const hiddenNames = new Set<string>();
  const diagRefs: DiagnosticDef<any>[] = [];

  for (const [name, entry] of Object.entries(rules.derived ?? {})) {
    if (Array.isArray(entry) && entry.length === 2 && entry[0] && SchemaKind in entry[0]) {
      const [typeSchema, exprLike] = entry as readonly [TSchema<any, any, any>, ExprLike<any>];
      derivedTypes[name] = typeSchema;
      members.push({
        m: 'derived',
        name,
        type: typeSchema.meta.name
          ? { k: 'named', name: typeSchema.meta.name, args: [] }
          : typeSchema.ir,
        expr: toIrExpr(exprLike),
        ...(typeSchema.annotations ? { annotations: typeSchema.annotations } : {}),
      });
    } else {
      members.push({
        m: 'derived',
        name,
        expr: toIrExpr(entry),
      });
    }
  }
  for (const [name, entry] of Object.entries(rules.hidden ?? {})) {
    hiddenNames.add(name);
    if (Array.isArray(entry) && entry.length === 2 && entry[0] && SchemaKind in entry[0]) {
      const [typeSchema, exprLike] = entry as readonly [TSchema<any, any, any>, ExprLike<any>];
      members.push({
        m: 'hidden',
        name,
        type: typeSchema.meta.name
          ? { k: 'named', name: typeSchema.meta.name, args: [] }
          : typeSchema.ir,
        expr: toIrExpr(exprLike),
      });
    } else {
      members.push({
        m: 'hidden',
        name,
        expr: toIrExpr(entry),
      });
    }
  }
  for (const a of rules.asserts ?? []) {
    if (a.diagDef) diagRefs.push(a.diagDef);
    members.push({
      m: 'assert',
      name: a.name,
      cond: toIrExpr(a.cond),
      ...(a.tail ? { tail: a.tail } : {}),
    });
  }
  const convertWhen = (w: WhenSpec): IrMember => {
    const body: IrMember[] = w.body.map((b) => {
      if (b.kind === 'when') return convertWhen(b);
      if (b.diagDef) diagRefs.push(b.diagDef);
      return {
        m: 'assert',
        name: b.name,
        cond: toIrExpr(b.cond),
        ...(b.tail ? { tail: b.tail } : {}),
      };
    });
    return { m: 'when', cond: toIrExpr(w.cond), body };
  };
  for (const w of rules.when ?? []) {
    members.push(convertWhen(w));
  }
  return { members, derivedTypes, hiddenNames, diagRefs };
}

function propsToIrMembers(props: Record<string, TSchema<any, any, any>>): IrMember[] {
  const members: IrMember[] = [];
  for (const [name, s] of Object.entries(props)) {
    const ann = s.annotations;
    if (s.meta.optional) {
      const inner = s.meta.innerSchema!;
      members.push({
        m: 'optional',
        name,
        type: inner.meta.name ? { k: 'named', name: inner.meta.name, args: [] } : inner.ir,
        ...(ann ? { annotations: ann } : {}),
      });
    } else if (s.meta.hasDefault) {
      const inner = s.meta.innerSchema!;
      const dfltExpr =
        s.meta.defaultRaw instanceof SchemaExpr || isIrExprObj(s.meta.defaultRaw)
          ? toIrExpr(s.meta.defaultRaw)
          : liftLiteralToIr(s.meta.defaultRaw, isFloatBased(inner));
      members.push({
        m: 'defaulted',
        name,
        type: inner.meta.name ? { k: 'named', name: inner.meta.name, args: [] } : inner.ir,
        expr: dfltExpr,
        ...(ann ? { annotations: ann } : {}),
      });
    } else {
      members.push({
        m: 'required',
        name,
        type: s.meta.name ? { k: 'named', name: s.meta.name, args: [] } : s.ir,
        ...(ann ? { annotations: ann } : {}),
      });
    }
  }
  return members;
}

export type StringOptions = BaseOptions & {
  pattern?: string;
  minLength?: number;
  maxLength?: number;
};

export type IntOptions = BaseOptions & {
  minimum?: bigint | number;
  maximum?: bigint | number;
  exclusiveMaximum?: bigint | number;
};

export type UintOptions = BaseOptions & {
  bits?: number;
  maximum?: bigint | number;
  exclusiveMaximum?: bigint | number;
};

export type NumberOptions = BaseOptions & {
  minimum?: number;
  maximum?: number;
  exclusiveMaximum?: number;
};

export type ArrayOptions = BaseOptions & {
  minItems?: number;
  maxItems?: number;
  exclusiveMaxItems?: number;
};

export const Type = {
  String(opts?: StringOptions): TSchema<string, string> {
    const preds: IrExpr[] = [];
    if (opts?.minLength !== undefined) preds.push(strLenPred('>=', opts.minLength));
    if (opts?.maxLength !== undefined) preds.push(strLenPred('<=', opts.maxLength));
    let ir: IrType;
    if (opts?.pattern !== undefined && preds.length > 0) {
      ir = {
        k: 'isect',
        arms: [
          { k: 'pattern', re: opts.pattern },
          { k: 'named', name: 'string', args: [], preds },
        ],
      };
    } else if (opts?.pattern !== undefined) {
      ir = { k: 'pattern', re: opts.pattern };
    } else if (preds.length > 0) {
      ir = { k: 'named', name: 'string', args: [], preds };
    } else {
      ir = { k: 'prim', name: 'string' };
    }
    return makeSchema(
      ir,
      { kind: opts?.pattern !== undefined && preds.length === 0 ? 'pattern' : 'string' },
      opts,
    );
  },

  Integer(opts?: IntOptions): TSchema<number, number> {
    const lo = opts?.minimum;
    const excl = opts?.exclusiveMaximum !== undefined;
    const hiVal = excl ? opts.exclusiveMaximum : opts?.maximum;
    const hasMin = lo !== undefined;
    const hasMax = hiVal !== undefined;
    let ir: IrType;
    if (lo !== undefined && hiVal !== undefined) {
      ir = {
        k: 'range',
        lo: numBound(lo, false),
        hi: numBound(hiVal, false),
        excl,
      };
    } else if (lo !== undefined || hiVal !== undefined) {
      const preds: IrExpr[] = [];
      if (lo !== undefined) preds.push(std.int.at_least(lo).ir);
      if (hiVal !== undefined) {
        const hiAdjusted = excl ? BigInt(hiVal) - 1n : BigInt(hiVal);
        preds.push(std.int.at_most(hiAdjusted).ir);
      }
      ir = { k: 'named', name: 'int', args: [], preds };
    } else {
      ir = { k: 'prim', name: 'int' };
    }
    return makeSchema(ir, { kind: hasMin && hasMax ? 'range' : 'int', intBounded: true }, opts);
  },

  Uint(opts?: UintOptions): TSchema<number, number> {
    let ir: IrType;
    if (opts?.bits !== undefined) {
      if (!Number.isInteger(opts.bits) || opts.bits < 1) {
        throw new Error(`Uint bits must be positive integer, got ${opts.bits}`);
      }
      const hi = (1n << BigInt(opts.bits)) - 1n;
      ir = {
        k: 'range',
        lo: { k: 'int', v: '0' },
        hi: { k: 'int', v: hi.toString() },
        excl: false,
      };
    } else if (opts?.exclusiveMaximum !== undefined || opts?.maximum !== undefined) {
      const excl = opts.exclusiveMaximum !== undefined;
      const hi = excl ? opts.exclusiveMaximum! : opts.maximum!;
      ir = {
        k: 'range',
        lo: { k: 'int', v: '0' },
        hi: numBound(hi, false),
        excl,
      };
    } else {
      ir = { k: 'named', name: 'int', args: [], preds: [std.int.at_least(0n).ir] };
    }
    return makeSchema(ir, { kind: 'uint', intBounded: true, uintFlag: true }, opts);
  },

  BigInt(opts?: IntOptions): TSchema<bigint, bigint> {
    const base = Type.Integer(opts);
    return makeSchema(base.ir, { kind: 'bigint', bigint: true }, opts);
  },

  Number(opts?: NumberOptions): TSchema<number, number> {
    const lo = opts?.minimum;
    const excl = opts?.exclusiveMaximum !== undefined;
    const hiVal = excl ? opts.exclusiveMaximum : opts?.maximum;
    let ir: IrType;
    if (lo !== undefined && hiVal !== undefined) {
      ir = {
        k: 'range',
        lo: numBound(lo, true),
        hi: numBound(hiVal, true),
        excl,
      };
    } else if (lo !== undefined || hiVal !== undefined) {
      const preds: IrExpr[] = [];
      if (lo !== undefined) preds.push(floatPred('>=', lo));
      if (hiVal !== undefined) preds.push(floatPred(excl ? '<' : '<=', hiVal));
      ir = { k: 'named', name: 'float', args: [], preds };
    } else {
      ir = { k: 'prim', name: 'float' };
    }
    return makeSchema(ir, { kind: 'float', floatFlag: true }, opts);
  },

  Boolean(opts?: BaseOptions): TSchema<boolean, boolean> {
    return makeSchema({ k: 'prim', name: 'bool' }, { kind: 'bool' }, opts);
  },

  Null(opts?: BaseOptions): TSchema<null, null> {
    return makeSchema({ k: 'prim', name: 'null' }, { kind: 'null' }, opts);
  },

  Literal<const V extends string | number | bigint | boolean | null>(
    v: V,
    opts?: BaseOptions,
  ): TSchema<V, V> {
    return makeSchema(
      { k: 'lit', value: liftScalarIr(v) },
      {
        kind: 'lit',
        litVal: v,
        bigint: typeof v === 'bigint',
        floatFlag: typeof v === 'number' && !Number.isInteger(v),
      },
      opts,
    );
  },

  Enum<const Values extends readonly (string | number | bigint | boolean | null)[]>(
    values: Values,
    opts?: BaseOptions,
  ): TSchema<Values[number], Values[number]> {
    const arms: IrType[] = values.map((v) => ({ k: 'lit', value: liftScalarIr(v) }));
    return makeSchema({ k: 'union', arms }, { kind: 'union' }, opts);
  },

  Nullable<S extends TSchema<any, any, any>>(
    schema: S,
    opts?: BaseOptions,
  ): TSchema<StaticInput<S> | null, Static<S> | null> {
    return makeSchema(
      {
        k: 'union',
        arms: [
          schema.meta.name ? { k: 'named', name: schema.meta.name, args: [] } : schema.ir,
          { k: 'prim', name: 'null' },
        ],
      },
      { kind: 'nullable', nullableInner: schema, innerSchema: schema },
      opts ?? { description: schema.meta.description, deprecated: schema.meta.deprecated },
    );
  },

  Optional<S extends TSchema<any, any, any>>(
    schema: S,
    opts?: BaseOptions,
  ): TSchema<StaticInput<S> | undefined, Static<S>, string, true> {
    return makeSchema(
      schema.ir,
      {
        kind: 'optional',
        optional: true,
        innerSchema: schema,
        bigint: schema.meta.bigint,
        intBounded: schema.meta.intBounded,
        floatFlag: schema.meta.floatFlag,
        uintFlag: schema.meta.uintFlag,
      },
      {
        name: opts?.name,
        description: opts?.description ?? schema.meta.description,
        deprecated: opts?.deprecated ?? schema.meta.deprecated,
      },
    );
  },

  Default<S extends TSchema<any, any, any>>(
    schema: S,
    defaultVal: StaticInput<S> | ExprLike<Static<S>>,
    opts?: BaseOptions,
  ): TSchema<StaticInput<S> | undefined, Static<S>> {
    return makeSchema(
      schema.ir,
      {
        kind: 'default',
        hasDefault: true,
        defaultRaw: defaultVal,
        innerSchema: schema,
        bigint: schema.meta.bigint,
        intBounded: schema.meta.intBounded,
        floatFlag: schema.meta.floatFlag,
        uintFlag: schema.meta.uintFlag,
      },
      {
        name: opts?.name,
        description: opts?.description ?? schema.meta.description,
        deprecated: opts?.deprecated ?? schema.meta.deprecated,
      },
    );
  },

  Array<S extends TSchema<any, any, any>>(
    elem: S,
    opts?: ArrayOptions,
  ): TSchema<StaticInput<S>[], Static<S>[]> {
    const ir: IrType = {
      k: 'array',
      elem: elem.meta.name ? { k: 'named', name: elem.meta.name, args: [] } : elem.ir,
      ...(opts?.minItems !== undefined
        ? { lo: { k: 'int', v: BigInt(opts.minItems).toString() } }
        : {}),
      ...(opts?.exclusiveMaxItems !== undefined
        ? { hi: { k: 'int', v: BigInt(opts.exclusiveMaxItems).toString() }, excl: true }
        : opts?.maxItems !== undefined
          ? { hi: { k: 'int', v: BigInt(opts.maxItems).toString() } }
          : {}),
    };
    return makeSchema(ir, { kind: 'array', elemSchema: elem }, opts);
  },

  Map<K extends TSchema<any, any, any>, V extends TSchema<any, any, any>>(
    keySchema: K,
    valSchema: V,
    opts?: BaseOptions,
  ): TSchema<Record<string, StaticInput<V>>, Record<string, Static<V>>> {
    return makeSchema(
      {
        k: 'map',
        key: keySchema.meta.name
          ? { k: 'named', name: keySchema.meta.name, args: [] }
          : keySchema.ir,
        val: valSchema.meta.name
          ? { k: 'named', name: valSchema.meta.name, args: [] }
          : valSchema.ir,
      },
      { kind: 'map', keySchema, valSchema },
      opts,
    );
  },

  Record<K extends TSchema<any, any, any>, V extends TSchema<any, any, any>>(
    keySchema: K,
    valSchema: V,
    opts?: BaseOptions,
  ): TSchema<Record<string, StaticInput<V>>, Record<string, Static<V>>> {
    return Type.Map(keySchema, valSchema, opts);
  },

  Union<const Arms extends readonly TSchema<any, any, any>[]>(
    arms: Arms,
    opts?: BaseOptions,
  ): TSchema<StaticInput<Arms[number]>, Static<Arms[number]>> {
    return makeSchema(
      {
        k: 'union',
        arms: arms.map((a) => (a.meta.name ? { k: 'named', name: a.meta.name, args: [] } : a.ir)),
      },
      { kind: 'union', arms: [...arms] },
      opts,
    );
  },

  Intersect<const Arms extends readonly TSchema<any, any, any>[]>(
    arms: Arms,
    opts?: BaseOptions,
  ): TSchema<any, any> {
    return makeSchema(
      {
        k: 'isect',
        arms: arms.map((a) => (a.meta.name ? { k: 'named', name: a.meta.name, args: [] } : a.ir)),
      },
      { kind: 'isect', arms: [...arms] },
      opts,
    );
  },

  Object<
    P extends Record<string, TSchema<any, any, any>>,
    R extends ObjectRulesSpec = Record<string, never>,
  >(
    props: P,
    rulesOrOptions?:
      (($: { [K in keyof P]: SchemaExpr<NonNullable<Static<P[K]>>> }) => R) | ObjectOptions,
    maybeOptions?: ObjectOptions,
  ): TSchema<Flatten<ObjectInputFromProps<P>>, Flatten<ObjectOutFromProps<P> & DerivedOut<R>>> {
    const hasRules = typeof rulesOrOptions === 'function';
    const opts = hasRules ? maybeOptions : rulesOrOptions;
    const members: IrMember[] = propsToIrMembers(props);
    let derivedTypes: Record<string, TSchema<any, any, any>> = {};
    let hiddenNames = new Set<string>();
    let diagRefs: DiagnosticDef<any>[] = [];
    let rulesBuilder: (($: any) => ObjectRulesSpec) | undefined;

    if (hasRules) {
      rulesBuilder = rulesOrOptions as ($: any) => R;
      const scope: Record<string, SchemaExpr<any>> = {};
      for (const k of Object.keys(props)) scope[k] = new SchemaExpr({ e: 'name', name: k });
      const rules = rulesBuilder(scope);
      const res = memberListFromRules(rules);
      members.push(...res.members);
      derivedTypes = res.derivedTypes;
      hiddenNames = res.hiddenNames;
      diagRefs = res.diagRefs;
    }

    return makeSchema(
      { k: 'record', members, open: Boolean(opts?.additionalProperties) },
      {
        kind: 'object',
        propSchemas: props,
        derivedTypes,
        hiddenNames,
        additionalProperties: Boolean(opts?.additionalProperties),
        rulesBuilder,
        diagRefs,
      },
      opts,
    );
  },

  Ref<Target extends TSchema<any, any, any> | string = string>(
    target: Target,
    opts?: BaseOptions,
  ): TSchema<
    RefPath<Target extends TSchema<any, infer Out, any> ? Out : Target>,
    RefPath<Target extends TSchema<any, infer Out, any> ? Out : Target>
  > {
    const tName = typeof target === 'string' ? target : target.meta.name;
    const ir: IrType = {
      k: 'named',
      name: 'ref',
      args: [tName ? { k: 'named', name: tName, args: [] } : (target as TSchema<any, any, any>).ir],
    };
    return makeSchema(
      ir,
      {
        kind: 'ref',
        refTarget: typeof target === 'string' ? undefined : target,
        refTargetName: tName,
      },
      opts,
    );
  },

  RefType<S extends TSchema<any, any, any> = TSchema<any, any, any>>(
    name: string,
    target?: S,
    opts?: BaseOptions,
  ): TSchema<StaticInput<S>, Static<S>> {
    return makeSchema(
      { k: 'named', name, args: [] },
      {
        kind: 'reftype',
        refTarget: target,
        refTargetName: name,
        bigint: target?.meta.bigint,
        intBounded: target?.meta.intBounded,
        floatFlag: target?.meta.floatFlag,
        uintFlag: target?.meta.uintFlag,
      },
      opts,
    );
  },

  Quantity(dimension: string, opts?: BaseOptions): TSchema<QuantityValue, QuantityValue> {
    return makeSchema(
      { k: 'named', name: 'quantity', args: [{ k: 'named', name: dimension, args: [] }] },
      { kind: 'quantity' },
      opts,
    );
  },

  Refine<S extends TSchema<any, any, any>>(
    base: S,
    predicate: (v: SchemaExpr<Static<S>>) => ExprLike<boolean>,
    opts: BaseOptions & { refineName?: string; as?: string } = {},
  ): TSchema<StaticInput<S>, Static<S>> {
    const { param, body } = withBinder(opts.as, (name) =>
      toIrExpr(predicate(new SchemaExpr({ e: 'name', name }))),
    );
    const predLambda: IrExpr = { e: 'lambda', params: [param], body };
    let ir: IrType;
    if (base.ir.k === 'named') {
      ir = {
        ...base.ir,
        preds: [...(base.ir.preds ?? []), predLambda],
      };
    } else if (base.ir.k === 'prim') {
      ir = { k: 'named', name: base.ir.name, args: [], preds: [predLambda] };
    } else if (opts.refineName) {
      ir = { k: 'named', name: opts.refineName, args: [], preds: [predLambda] };
    } else {
      ir = {
        k: 'named',
        name: '__RefineBase',
        args: [],
        ext: base.ir,
        preds: [predLambda],
      };
    }
    return makeSchema(
      ir,
      {
        kind: 'refine',
        innerSchema: base,
        bigint: base.meta.bigint,
        intBounded: base.meta.intBounded,
        floatFlag: base.meta.floatFlag,
        uintFlag: base.meta.uintFlag,
        refineName: opts.refineName,
      },
      opts,
    );
  },
};

// ---------------- Ref helper ----------------

export function resolveRef<Root, Target>(
  root: Root,
  refPath: RefPath<Target>,
): (Target extends string ? unknown : Target) | undefined;
export function resolveRef<Root, T = unknown>(root: Root, refPath: string): T | undefined;
export function resolveRef<Root, T = unknown>(root: Root, refPath: string): T | undefined {
  if (!refPath) return undefined;
  let segs: Seg[];
  try {
    segs = parsePath(refPath, '$');
  } catch {
    return undefined;
  }
  if (segs.length === 0 || segText(segs[0]) !== '$') return undefined;
  let cur: unknown = root;
  for (let i = 1; i < segs.length; i++) {
    if (cur === null || cur === undefined) return undefined;
    const seg = segs[i];
    if (typeof seg === 'number') {
      if (!Array.isArray(cur) || seg < 0 || seg >= cur.length) return undefined;
      cur = cur[seg];
    } else {
      if (typeof cur !== 'object' || Array.isArray(cur)) return undefined;
      const key = String(segText(seg));
      cur = (cur as Record<string, unknown>)[key];
    }
  }
  return cur as T;
}

// ---------------- Standard Schema v1 ----------------

export interface StandardSchemaV1<Input = unknown, Output = Input> {
  readonly '~standard': {
    readonly version: 1;
    readonly vendor: string;
    readonly validate: (
      value: unknown,
    ) =>
      | { readonly value: Output; readonly issues?: undefined }
      | { readonly issues: readonly { message: string; path?: readonly PropertyKey[] }[] };
    readonly types?: {
      readonly input: Input;
      readonly output: Output;
    };
  };
}

export type StandardOptions = {
  failOnWarn?: boolean;
  onWarnings?: (warnings: SchemaIssue[]) => void;
};

// ---------------- Host JS <-> CoreValue & Structural Fast Path ----------------

function findSchemaNamed(
  s: TSchema<any, any, any>,
  namedSchemas: Map<TSchema<any, any, any>, string>,
  diags: Map<string, DiagnosticDef<any>>,
  schemasByName: Map<string, TSchema<any, any, any>>,
  autoCount: { n: number },
): void {
  const visitExpr = (ex: ExprLike<any> | undefined) => {
    if (ex instanceof SchemaExpr) {
      for (const r of ex.refs) visitSchema(r);
    }
  };
  const visitSchema = (sc: TSchema<any, any, any>) => {
    if (sc.meta.name && !schemasByName.has(sc.meta.name)) {
      schemasByName.set(sc.meta.name, sc);
      namedSchemas.set(sc, sc.meta.name);
    }
    for (const d of sc.meta.diagRefs ?? []) {
      if (!diags.has(d.diagName)) {
        diags.set(d.diagName, d);
        for (const r of d.refs) visitSchema(r);
      }
    }
    if (sc.meta.kind === 'reftype' && sc.meta.refTarget && sc.meta.refTargetName) {
      if (!schemasByName.has(sc.meta.refTargetName)) {
        schemasByName.set(sc.meta.refTargetName, sc.meta.refTarget);
        namedSchemas.set(sc.meta.refTarget, sc.meta.refTargetName);
      }
      visitSchema(sc.meta.refTarget);
    }
    if (sc.meta.kind === 'ref' && sc.meta.refTarget) {
      let nm = namedSchemas.get(sc.meta.refTarget) ?? sc.meta.refTarget.meta.name;
      if (!nm) {
        nm = `__RefTarget${++autoCount.n}`;
        namedSchemas.set(sc.meta.refTarget, nm);
        schemasByName.set(nm, sc.meta.refTarget);
      } else if (!schemasByName.has(nm)) {
        schemasByName.set(nm, sc.meta.refTarget);
        namedSchemas.set(sc.meta.refTarget, nm);
      }
      visitSchema(sc.meta.refTarget);
    }
    if (sc.meta.innerSchema) visitSchema(sc.meta.innerSchema);
    if (sc.meta.elemSchema) visitSchema(sc.meta.elemSchema);
    if (sc.meta.keySchema) visitSchema(sc.meta.keySchema);
    if (sc.meta.valSchema) visitSchema(sc.meta.valSchema);
    if (sc.meta.arms) sc.meta.arms.forEach(visitSchema);
    if (sc.meta.propSchemas) {
      for (const ps of Object.values(sc.meta.propSchemas)) visitSchema(ps);
    }
    if (sc.meta.derivedTypes) {
      for (const dt of Object.values(sc.meta.derivedTypes)) visitSchema(dt);
    }
    if (sc.meta.defaultRaw !== undefined) visitExpr(sc.meta.defaultRaw as ExprLike<any>);
    if (sc.meta.rulesBuilder) {
      const dummy: Record<string, SchemaExpr<any>> = {};
      for (const k of Object.keys(sc.meta.propSchemas ?? {})) {
        dummy[k] = new SchemaExpr({ e: 'name', name: k });
      }
      const res = sc.meta.rulesBuilder(dummy);
      for (const v of Object.values(res.derived ?? {})) {
        if (Array.isArray(v) && v.length === 2 && v[0] && SchemaKind in v[0]) {
          visitSchema(v[0] as TSchema<any, any, any>);
          visitExpr(v[1] as ExprLike<any>);
        } else {
          visitExpr(v as ExprLike<any>);
        }
      }
      for (const v of Object.values(res.hidden ?? {})) {
        if (Array.isArray(v) && v.length === 2 && v[0] && SchemaKind in v[0]) {
          visitSchema(v[0] as TSchema<any, any, any>);
          visitExpr(v[1] as ExprLike<any>);
        } else {
          visitExpr(v as ExprLike<any>);
        }
      }
      for (const a of res.asserts ?? []) {
        for (const r of a.refs) visitSchema(r);
      }
      for (const w of res.when ?? []) {
        for (const r of w.refs) visitSchema(r);
      }
    }
  };
  visitSchema(s);
}

function resolveIrRefs(
  sc: TSchema<any, any, any>,
  namedSchemas: Map<TSchema<any, any, any>, string>,
  isRootDecl = false,
): IrType {
  const registeredName = namedSchemas.get(sc);
  if (!isRootDecl && registeredName) {
    return { k: 'named', name: registeredName, args: [] };
  }
  switch (sc.meta.kind) {
    case 'optional':
    case 'default':
      return resolveIrRefs(sc.meta.innerSchema!, namedSchemas, false);
    case 'nullable':
      return {
        k: 'union',
        arms: [
          resolveIrRefs(sc.meta.nullableInner!, namedSchemas, false),
          { k: 'prim', name: 'null' },
        ],
      };
    case 'array': {
      const base = sc.ir as Extract<IrType, { k: 'array' }>;
      return {
        ...base,
        elem: resolveIrRefs(sc.meta.elemSchema!, namedSchemas, false),
      };
    }
    case 'map':
      return {
        k: 'map',
        key: resolveIrRefs(sc.meta.keySchema!, namedSchemas, false),
        val: resolveIrRefs(sc.meta.valSchema!, namedSchemas, false),
      };
    case 'union':
      return sc.meta.arms
        ? {
            k: 'union',
            arms: sc.meta.arms.map((a) => resolveIrRefs(a, namedSchemas, false)),
          }
        : sc.ir;
    case 'isect':
      return sc.meta.arms
        ? {
            k: 'isect',
            arms: sc.meta.arms.map((a) => resolveIrRefs(a, namedSchemas, false)),
          }
        : sc.ir;
    case 'ref': {
      if (sc.meta.refTarget) {
        return {
          k: 'named',
          name: 'ref',
          args: [resolveIrRefs(sc.meta.refTarget, namedSchemas, false)],
        };
      }
      return sc.ir;
    }
    case 'object': {
      const propMembers = propsToIrMembers(sc.meta.propSchemas ?? {}).map((mem) => {
        if (mem.m !== 'optional' && mem.m !== 'defaulted' && mem.m !== 'required') return mem;
        const ps = sc.meta.propSchemas![mem.name];
        const inner = ps.meta.optional || ps.meta.hasDefault ? ps.meta.innerSchema! : ps;
        const resolvedTy = resolveIrRefs(inner, namedSchemas, false);
        return { ...mem, type: resolvedTy };
      });
      const rec = sc.ir as Extract<IrType, { k: 'record' }>;
      const ruleMembers = rec.members
        .slice(Object.keys(sc.meta.propSchemas ?? {}).length)
        .map((mem) => {
          if (mem.m === 'derived' && sc.meta.derivedTypes?.[mem.name]) {
            return {
              ...mem,
              type: resolveIrRefs(sc.meta.derivedTypes[mem.name], namedSchemas, false),
            };
          }
          return mem;
        });
      return {
        k: 'record',
        members: [...propMembers, ...ruleMembers],
        open: Boolean(sc.meta.additionalProperties),
      };
    }
    default:
      return sc.ir;
  }
}

export type SchemaCompileInput<Root extends TSchema<any, any, any> = TSchema<any, any, any>> = {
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
  root: Root;
  moduleId?: string;
  engineMode?: 'auto' | 'core';
};

export type SchemaCompileOptions = {
  engineMode?: 'auto' | 'core';
  moduleId?: string;
};

function checkTypePureStructural(ty: IrType): boolean {
  switch (ty.k) {
    case 'prim':
    case 'lit':
    case 'range':
    case 'pattern':
      return true;
    case 'array':
      return !ty.lo?.k || ty.lo.k === 'int'
        ? !ty.hi?.k || ty.hi.k === 'int'
          ? checkTypePureStructural(ty.elem)
          : false
        : false;
    case 'map':
      return checkTypePureStructural(ty.key) && checkTypePureStructural(ty.val);
    case 'union':
    case 'isect':
      return ty.arms.every(checkTypePureStructural);
    case 'func':
      return false;
    case 'named':
      if (ty.name === 'ref' || ty.name === 'quantity') return false;
      if (ty.preds && ty.preds.length > 0) return false;
      if (ty.ext) return false;
      return ty.args.every(checkTypePureStructural);
    case 'record':
      return ty.members.every(
        (mem) =>
          (mem.m === 'required' || mem.m === 'optional') && checkTypePureStructural(mem.type),
      );
  }
}

export function isPureStructuralEnvelope(envelope: IrEnvelope): boolean {
  if (envelope.modules.length !== 1) return false;
  const mod = envelope.modules[0];
  for (const decl of mod.declarations) {
    if (decl.d === 'type') {
      if (decl.tail || (decl.params && decl.params.length > 0)) return false;
      if (!checkTypePureStructural(decl.type)) return false;
    } else if (decl.d === 'input') {
      if (decl.fallback) return false;
      if (!checkTypePureStructural(decl.type)) return false;
    } else {
      return false;
    }
  }
  return true;
}

// Precompiled structural FastPlan preserving 100% parity with `Engine.bind`
type FastDiag = {
  severity: IrSeverity;
  id?: string;
  message: string;
  segs: Seg[];
  code?: string;
};

type FastTail = { id?: string; message: string };

type FastUnionLeaf = {
  plan: FastPlan;
  discSets: Map<string, unknown[]>;
};

type FastSingleDisc = {
  field: string;
  byLit: Map<unknown, FastPlan>;
  hasBigInt: boolean;
};

type FastUnionArm = {
  kindTag:
    | 'int'
    | 'float'
    | 'bool'
    | 'string'
    | 'null'
    | 'lit'
    | 'range_int'
    | 'range_float'
    | 'pattern'
    | 'arr'
    | 'rec'
    | 'other';
  litVal?: unknown;
  isBigIntLit?: boolean;
  plan: FastPlan;
};

type FastMemberPlan = {
  name: string;
  optional: boolean;
  plans: FastPlan[];
};

type FastRecPlan = {
  t: 'rec';
  name: string | undefined;
  closedSuffix: string;
  open: boolean;
  declaredSet: Set<string>;
  members: FastMemberPlan[];
  tail?: FastTail;
};

type FastPlan =
  | {
      t: 'prim';
      name: 'int' | 'float' | 'bool' | 'string' | 'null' | string;
      wantsBigInt: boolean;
      tail?: FastTail;
    }
  | {
      t: 'lit';
      v: unknown;
      isBigInt: boolean;
      isNumber: boolean;
      wantsBigInt: boolean;
      failMsg: string;
      tail?: FastTail;
    }
  | {
      t: 'range';
      base: 'int' | 'float';
      loBig?: bigint;
      hiBig?: bigint;
      loSafeNum?: number;
      hiSafeNum?: number;
      loFloat: number;
      hiFloat: number;
      excl: boolean;
      wantsBigInt: boolean;
      failExpectedMsg: string;
      failRangeMsg: string;
      tail?: FastTail;
    }
  | {
      t: 'pattern';
      src: string;
      re: RegExp;
      failMsg: string;
      tail?: FastTail;
    }
  | {
      t: 'arr';
      elem: FastPlan;
      lo: number | undefined;
      hi: number | undefined;
      tail?: FastTail;
    }
  | {
      t: 'map';
      key: FastPlan;
      val: FastPlan;
      tail?: FastTail;
    }
  | FastRecPlan
  | {
      t: 'union';
      leaves: FastUnionLeaf[];
      topDiscNames: string[];
      singleDisc?: FastSingleDisc;
      arms: FastUnionArm[];
      tail?: FastTail;
    }
  | {
      t: 'isect';
      arms: FastPlan[];
      tail?: FastTail;
    }
  | { t: 'any'; tail?: FastTail }
  | { t: 'other'; kindName: string; tail?: FastTail };

const FAST_TAINT: unique symbol = Symbol('decl.fastTaint');
const SAFE_MAX_BIG = BigInt(Number.MAX_SAFE_INTEGER);
const SAFE_MIN_BIG = BigInt(Number.MIN_SAFE_INTEGER);
function isOwnEnum(obj: Record<string, unknown>, key: string): boolean {
  return Object.prototype.propertyIsEnumerable.call(obj, key);
}

function extractFastTail(rt: RT): FastTail | undefined {
  const tail = rt?.tail;
  if (tail && tail.t === 'inline') {
    return {
      ...(rt.name !== undefined ? { id: rt.name as string } : {}),
      message: (tail.template as unknown[]).filter((p) => typeof p === 'string').join(''),
    };
  }
  return undefined;
}

function fastSetOf(leaf: RT, dn: string): unknown[] | null {
  const mem = leaf.members.find((x: any) => x.name === dn);
  const t = mem?.type;
  if (!t) return null;
  if (t.t === 'lit') return [t.v];
  if (t.t === 'union' && t.arms.every((a: RT) => a.t === 'lit')) return t.arms.map((a: any) => a.v);
  return null;
}

function fastLitEq(mv: unknown, target: unknown): boolean {
  if (typeof target === 'bigint') {
    return (
      mv === target || (typeof mv === 'number' && Number.isSafeInteger(mv) && BigInt(mv) === target)
    );
  }
  return mv === target;
}

function fastFail(
  tail: FastTail | undefined,
  segs: Seg[],
  msg: string,
  code: string,
  diags: FastDiag[],
): typeof FAST_TAINT {
  if (tail) {
    diags.push({
      severity: 'error',
      ...(tail.id !== undefined ? { id: tail.id } : {}),
      message: tail.message,
      segs: segs.slice(),
      code: 'E4001',
    });
  } else {
    diags.push({ severity: 'error', message: msg, segs: segs.slice(), code });
  }
  return FAST_TAINT;
}

function stepSchemaTarget(
  cur: TSchema<any, any, any>,
  schemasByName: Map<string, TSchema<any, any, any>>,
  unwrapNullable: boolean,
): TSchema<any, any, any> | undefined {
  if (cur.meta.kind === 'optional' || cur.meta.kind === 'default' || cur.meta.kind === 'refine') {
    if (cur.meta.innerSchema) return cur.meta.innerSchema;
  }
  if (cur.meta.kind === 'reftype') {
    return (
      cur.meta.refTarget ??
      (cur.meta.refTargetName ? schemasByName.get(cur.meta.refTargetName) : undefined)
    );
  }
  if (unwrapNullable && cur.meta.kind === 'nullable' && cur.meta.nullableInner) {
    return cur.meta.nullableInner;
  }
  return undefined;
}

function unwrapFastSchema(
  schema: TSchema<any, any, any> | undefined,
  schemasByName: Map<string, TSchema<any, any, any>>,
): TSchema<any, any, any> | undefined {
  let cur = schema;
  for (let steps = 0; cur && steps < 8; steps++) {
    const next = stepSchemaTarget(cur, schemasByName, false);
    if (!next) return cur;
    cur = next;
  }
  cur = schema;
  const seen = new Set<TSchema<any, any, any>>();
  while (cur && !seen.has(cur)) {
    seen.add(cur);
    const next = stepSchemaTarget(cur, schemasByName, false);
    if (!next) break;
    cur = next;
  }
  return cur;
}

function collectUnionObjectSchemas(
  schema: TSchema<any, any, any> | undefined,
  schemasByName: Map<string, TSchema<any, any, any>>,
  out: Map<string, TSchema<any, any, any>>,
  seen = new Set<TSchema<any, any, any>>(),
): void {
  const s = unwrapFastSchema(schema, schemasByName);
  if (!s || seen.has(s)) return;
  seen.add(s);
  if (s.meta.name && s.meta.kind === 'object' && !out.has(s.meta.name)) {
    out.set(s.meta.name, s);
  }
  if (s.meta.arms) {
    for (const arm of s.meta.arms) collectUnionObjectSchemas(arm, schemasByName, out, seen);
  }
  if (s.meta.nullableInner) {
    collectUnionObjectSchemas(s.meta.nullableInner, schemasByName, out, seen);
  }
}

function classifyUnionArm(rt: RT): Omit<FastUnionArm, 'plan'> {
  switch (rt.t) {
    case 'prim':
      if (
        rt.name === 'int' ||
        rt.name === 'float' ||
        rt.name === 'bool' ||
        rt.name === 'string' ||
        rt.name === 'null'
      ) {
        return { kindTag: rt.name };
      }
      return { kindTag: 'other' };
    case 'lit':
      return {
        kindTag: 'lit',
        litVal: rt.v,
        isBigIntLit: typeof rt.v === 'bigint',
      };
    case 'range':
      return { kindTag: rt.base === 'int' ? 'range_int' : 'range_float' };
    case 'pattern':
      return { kindTag: 'pattern' };
    case 'arr':
      return { kindTag: 'arr' };
    case 'rec':
    case 'map':
      return { kindTag: 'rec' };
    default:
      return { kindTag: 'other' };
  }
}

function compileFastPlan(
  rt: RT,
  schema: TSchema<any, any, any> | undefined,
  schemasByName: Map<string, TSchema<any, any, any>>,
  recCache: Map<RT, Map<TSchema<any, any, any> | undefined, FastRecPlan>>,
): FastPlan {
  const s = unwrapFastSchema(schema, schemasByName);
  const tail = extractFastTail(rt);
  switch (rt.t) {
    case 'prim':
      return {
        t: 'prim',
        name: String(rt.name),
        wantsBigInt: Boolean(s?.meta.bigint),
        tail,
      };
    case 'lit':
      return {
        t: 'lit',
        v: rt.v,
        isBigInt: typeof rt.v === 'bigint',
        isNumber: typeof rt.v === 'number',
        wantsBigInt: Boolean(s?.meta.bigint),
        failMsg: `expected ${JSON.stringify(String(rt.v))}`,
        tail,
      };
    case 'range': {
      const base: 'int' | 'float' = rt.base === 'int' ? 'int' : 'float';
      const excl = Boolean(rt.excl);
      if (base === 'int') {
        const loBig = typeof rt.lo === 'bigint' ? rt.lo : BigInt(rt.lo);
        const hiBig = typeof rt.hi === 'bigint' ? rt.hi : BigInt(rt.hi);
        const fits = loBig >= SAFE_MIN_BIG && hiBig <= SAFE_MAX_BIG;
        return {
          t: 'range',
          base,
          loBig,
          hiBig,
          loSafeNum: fits ? Number(loBig) : undefined,
          hiSafeNum: fits ? Number(hiBig) : undefined,
          loFloat: Number(loBig),
          hiFloat: Number(hiBig),
          excl,
          wantsBigInt: Boolean(s?.meta.bigint),
          failExpectedMsg: 'expected int in range',
          failRangeMsg: `out of range ${loBig.toString()}..${excl ? '<' : ''}${hiBig.toString()}`,
          tail,
        };
      }
      const loFloat = typeof rt.lo === 'bigint' ? Number(rt.lo) : Number(rt.lo);
      const hiFloat = typeof rt.hi === 'bigint' ? Number(rt.hi) : Number(rt.hi);
      return {
        t: 'range',
        base,
        loFloat,
        hiFloat,
        excl,
        wantsBigInt: false,
        failExpectedMsg: 'expected float in range',
        failRangeMsg: `out of range ${String(rt.lo)}..${excl ? '<' : ''}${String(rt.hi)}`,
        tail,
      };
    }
    case 'pattern':
      return {
        t: 'pattern',
        src: String(rt.src),
        re: rt.re as RegExp,
        failMsg: `does not match /${String(rt.src)}/`,
        tail,
      };
    case 'arr':
      return {
        t: 'arr',
        elem: compileFastPlan(rt.elem, s?.meta.elemSchema, schemasByName, recCache),
        lo: rt.lo as number | undefined,
        hi: rt.hi as number | undefined,
        tail,
      };
    case 'map':
      return {
        t: 'map',
        key: compileFastPlan(rt.key, s?.meta.keySchema, schemasByName, recCache),
        val: compileFastPlan(rt.val, s?.meta.valSchema, schemasByName, recCache),
        tail,
      };
    case 'rec': {
      let bySchema = recCache.get(rt);
      if (!bySchema) {
        bySchema = new Map();
        recCache.set(rt, bySchema);
      }
      const cached = bySchema.get(s);
      if (cached) return cached;
      const recName = rt.name as string | undefined;
      const declaredSet = new Set<string>();
      const members: FastMemberPlan[] = [];
      const plan: FastRecPlan = {
        t: 'rec',
        name: recName,
        closedSuffix: recName ? ' ' + recName : '',
        open: Boolean(rt.open),
        declaredSet,
        members,
        tail,
      };
      bySchema.set(s, plan);
      const props = s?.meta.propSchemas;
      for (const mem of rt.members as any[]) {
        const memName = String(mem.name);
        declaredSet.add(memName);
        const memSchema = props ? props[memName] : undefined;
        const tys: RT[] = mem.conj ?? [mem.type];
        members.push({
          name: memName,
          optional: mem.kind === 'opt',
          plans: tys.map((subTy) => compileFastPlan(subTy, memSchema, schemasByName, recCache)),
        });
      }
      return plan;
    }
    case 'union': {
      const leafRts = leafRecs(rt);
      const armObjSchemas = new Map<string, TSchema<any, any, any>>();
      if (leafRts.length > 0) collectUnionObjectSchemas(s, schemasByName, armObjSchemas);
      const leaves: FastUnionLeaf[] = [];
      let topDiscNames: string[] = [];
      let singleDisc: FastSingleDisc | undefined;
      if (leafRts.length > 0) {
        const leafSchemas = leafRts.map((leaf) =>
          leaf.name ? armObjSchemas.get(String(leaf.name)) : undefined,
        );
        topDiscNames = (leafRts[0].members as any[])
          .map((mem) => String(mem.name))
          .filter((dn) => leafRts.every((l) => fastSetOf(l, dn) !== null));
        for (let i = 0; i < leafRts.length; i++) {
          const leaf = leafRts[i];
          const discSets = new Map<string, unknown[]>();
          for (const mem of leaf.members as any[]) {
            const vals = fastSetOf(leaf, String(mem.name));
            if (vals !== null) discSets.set(String(mem.name), vals);
          }
          leaves.push({
            plan: compileFastPlan(leaf, leafSchemas[i], schemasByName, recCache),
            discSets,
          });
        }
        for (const dn of topDiscNames) {
          const byLit = new Map<unknown, FastPlan>();
          let disjoint = true;
          let hasBigInt = false;
          for (const leaf of leaves) {
            const vals = leaf.discSets.get(dn)!;
            for (const v of vals) {
              if (typeof v === 'bigint') hasBigInt = true;
              if (byLit.has(v)) {
                disjoint = false;
                break;
              }
              byLit.set(v, leaf.plan);
            }
            if (!disjoint) break;
          }
          if (disjoint) {
            singleDisc = { field: dn, byLit, hasBigInt };
            break;
          }
        }
      }
      const arms: FastUnionArm[] = (rt.arms as RT[]).map((armRt, i) => {
        const armSchema = s?.meta.nullableInner ?? s?.meta.arms?.[i];
        return {
          ...classifyUnionArm(armRt),
          plan: compileFastPlan(armRt, armSchema, schemasByName, recCache),
        };
      });
      return { t: 'union', leaves, topDiscNames, singleDisc, arms, tail };
    }
    case 'isectN':
      return {
        t: 'isect',
        arms: (rt.arms as RT[]).map((armRt, i) =>
          compileFastPlan(armRt, s?.meta.arms?.[i], schemasByName, recCache),
        ),
        tail,
      };
    case 'any':
      return { t: 'any', tail };
    default:
      return { t: 'other', kindName: String(rt.t), tail };
  }
}

function fastArmMatches(raw: unknown, arm: FastUnionArm): boolean {
  switch (arm.kindTag) {
    case 'int':
      return typeof raw === 'bigint' || (typeof raw === 'number' && Number.isSafeInteger(raw));
    case 'float':
      return typeof raw === 'number' && Number.isFinite(raw);
    case 'bool':
      return typeof raw === 'boolean';
    case 'string':
      return typeof raw === 'string';
    case 'null':
      return raw === null;
    case 'lit':
      if (arm.isBigIntLit) {
        return (
          raw === arm.litVal ||
          (typeof raw === 'number' && Number.isSafeInteger(raw) && BigInt(raw) === arm.litVal)
        );
      }
      return raw === arm.litVal;
    case 'range_int':
      return typeof raw === 'bigint' || (typeof raw === 'number' && Number.isSafeInteger(raw));
    case 'range_float':
      return typeof raw === 'number' && Number.isFinite(raw);
    case 'pattern':
      return typeof raw === 'string';
    case 'arr':
      return Array.isArray(raw);
    case 'rec':
      return raw !== null && typeof raw === 'object' && !Array.isArray(raw);
    case 'other':
      return true;
  }
}

function buildJobjLookup(entries: [string, unknown][]): Map<string, unknown> {
  const m = new Map<string, unknown>();
  for (let i = 0; i < entries.length; i++) {
    const [k, v] = entries[i];
    if (v !== undefined) m.set(k, v);
  }
  return m;
}

function routeLeafPlan(
  raw: Record<string, unknown>,
  isJobj: boolean,
  leaves: FastUnionLeaf[],
  topDiscNames: string[],
  singleDisc: FastSingleDisc | undefined,
): FastPlan | null {
  if (!isJobj && singleDisc) {
    if (isOwnEnum(raw, singleDisc.field)) {
      const mv = raw[singleDisc.field];
      if (mv !== undefined) {
        const direct = singleDisc.byLit.get(mv);
        if (direct) return direct;
        if (singleDisc.hasBigInt && typeof mv === 'number' && Number.isSafeInteger(mv)) {
          return singleDisc.byLit.get(BigInt(mv)) ?? null;
        }
        return null;
      }
    }
  }
  const entryMap = isJobj ? buildJobjLookup((raw as any).entries) : null;
  const getVal = (dn: string): unknown => {
    if (entryMap) return entryMap.get(dn);
    return isOwnEnum(raw, dn) ? raw[dn] : undefined;
  };
  const route = (cands: FastUnionLeaf[], names: string[]): FastPlan | null => {
    if (cands.length <= 1) return cands[0]?.plan ?? null;
    for (let i = 0; i < names.length; i++) {
      const dn = names[i];
      const mv = getVal(dn);
      if (mv === undefined) continue;
      const kept: FastUnionLeaf[] = [];
      for (let j = 0; j < cands.length; j++) {
        const vals = cands[j].discSets.get(dn);
        if (vals && vals.some((v) => fastLitEq(mv, v))) kept.push(cands[j]);
      }
      if (kept.length >= 1 && kept.length < cands.length) {
        if (kept.length === 1) return kept[0].plan;
        const subNames: string[] = [];
        for (const [fn] of kept[0].discSets) {
          if (kept.every((l) => l.discSets.has(fn))) subNames.push(fn);
        }
        const r = route(kept, subNames);
        if (r) return r;
      }
    }
    return null;
  };
  return route(leaves, topDiscNames);
}

function checkFast(raw: unknown, plan: FastPlan, fromJson: boolean): boolean {
  switch (plan.t) {
    case 'prim': {
      const nm = plan.name;
      if (nm === 'string') return typeof raw === 'string';
      if (nm === 'bool') return typeof raw === 'boolean';
      if (nm === 'null') return raw === null;
      if (nm === 'int') {
        if (typeof raw === 'bigint') {
          return plan.wantsBigInt || (raw <= SAFE_MAX_BIG && raw >= SAFE_MIN_BIG);
        }
        return !fromJson && typeof raw === 'number' && Number.isSafeInteger(raw);
      }
      if (nm === 'float') {
        if (typeof raw === 'number') return Number.isFinite(raw);
        if (typeof raw === 'bigint') {
          const n = Number(raw);
          return Number.isFinite(n) && BigInt(n) === raw;
        }
        return false;
      }
      return false;
    }
    case 'lit': {
      if (plan.isBigInt) {
        if (typeof raw === 'bigint') {
          if (raw !== plan.v) return false;
          return plan.wantsBigInt || (raw <= SAFE_MAX_BIG && raw >= SAFE_MIN_BIG);
        }
        return (
          !fromJson &&
          typeof raw === 'number' &&
          Number.isSafeInteger(raw) &&
          BigInt(raw) === plan.v
        );
      }
      if (plan.isNumber) {
        if (typeof raw === 'number') return raw === plan.v;
        if (typeof raw === 'bigint') return Number(raw) === plan.v;
        return false;
      }
      return raw === plan.v;
    }
    case 'range': {
      if (plan.base === 'int') {
        if (!fromJson && typeof raw === 'number' && plan.loSafeNum !== undefined) {
          return (
            Number.isSafeInteger(raw) &&
            raw >= plan.loSafeNum &&
            (plan.excl ? raw < plan.hiSafeNum! : raw <= plan.hiSafeNum!)
          );
        }
        let bv: bigint;
        if (typeof raw === 'bigint') bv = raw;
        else if (!fromJson && typeof raw === 'number' && Number.isSafeInteger(raw)) {
          bv = BigInt(raw);
        } else {
          return false;
        }
        if (bv < plan.loBig! || (plan.excl ? bv >= plan.hiBig! : bv > plan.hiBig!)) return false;
        return plan.wantsBigInt || (bv <= SAFE_MAX_BIG && bv >= SAFE_MIN_BIG);
      }
      let nv: number;
      if (typeof raw === 'number' && Number.isFinite(raw)) {
        nv = raw === 0 ? 0 : raw;
      } else if (typeof raw === 'bigint') {
        const n = Number(raw);
        if (!Number.isFinite(n) || BigInt(n) !== raw) return false;
        nv = n;
      } else {
        return false;
      }
      return nv >= plan.loFloat && (plan.excl ? nv < plan.hiFloat : nv <= plan.hiFloat);
    }
    case 'pattern':
      return typeof raw === 'string' && plan.re.test(raw);
    case 'arr': {
      if (!Array.isArray(raw)) return false;
      if (
        plan.lo !== undefined &&
        (raw.length < plan.lo || (plan.hi !== undefined && raw.length > plan.hi))
      ) {
        return false;
      }
      const elemPlan = plan.elem;
      for (let i = 0; i < raw.length; i++) {
        if (!checkFast(raw[i], elemPlan, fromJson)) return false;
      }
      return true;
    }
    case 'map': {
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return false;
      if ((raw as any).__jobj) {
        const entries = (raw as any).entries as [string, unknown][];
        for (let i = 0; i < entries.length; i++) {
          const [k, v] = entries[i];
          if (!checkFast(k, plan.key, false) || !checkFast(v, plan.val, fromJson)) return false;
        }
        return true;
      }
      const obj = raw as Record<string, unknown>;
      const keys = Object.keys(obj);
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i];
        const v = obj[k];
        if (v === undefined) continue;
        if (!checkFast(k, plan.key, false) || !checkFast(v, plan.val, fromJson)) return false;
      }
      return true;
    }
    case 'rec': {
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return false;
      if ((raw as any).__jobj) {
        const map = buildJobjLookup((raw as any).entries as [string, unknown][]);
        if (!plan.open) {
          for (const k of map.keys()) {
            if (!plan.declaredSet.has(k)) return false;
          }
        }
        const members = plan.members;
        for (let i = 0; i < members.length; i++) {
          const mem = members[i];
          const v = map.get(mem.name);
          if (v === undefined) {
            if (!mem.optional) return false;
            continue;
          }
          const plans = mem.plans;
          for (let j = 0; j < plans.length; j++) {
            if (!checkFast(v, plans[j], fromJson)) return false;
          }
        }
        return true;
      }
      const obj = raw as Record<string, unknown>;
      const members = plan.members;
      let presentDeclared = 0;
      for (let i = 0; i < members.length; i++) {
        const mem = members[i];
        if (isOwnEnum(obj, mem.name)) {
          const v = obj[mem.name];
          if (v !== undefined) {
            presentDeclared++;
            const plans = mem.plans;
            if (plans.length === 1) {
              if (!checkFast(v, plans[0], fromJson)) return false;
            } else {
              for (let j = 0; j < plans.length; j++) {
                if (!checkFast(v, plans[j], fromJson)) return false;
              }
            }
            continue;
          }
        }
        if (!mem.optional) return false;
      }
      if (plan.open) return true;
      const keys = Object.keys(obj);
      if (keys.length === presentDeclared) return true;
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i];
        if (!plan.declaredSet.has(k) && obj[k] !== undefined) return false;
      }
      return true;
    }
    case 'union': {
      const isObjLike = raw !== null && typeof raw === 'object' && !Array.isArray(raw);
      if (isObjLike && plan.leaves.length > 0) {
        const leafPlan = routeLeafPlan(
          raw as Record<string, unknown>,
          Boolean((raw as any).__jobj),
          plan.leaves,
          plan.topDiscNames,
          plan.singleDisc,
        );
        if (!leafPlan) return false;
        return checkFast(raw, leafPlan, fromJson);
      }
      const arms = plan.arms;
      for (let i = 0; i < arms.length; i++) {
        if (fastArmMatches(raw, arms[i])) return checkFast(raw, arms[i].plan, fromJson);
      }
      return false;
    }
    case 'isect': {
      for (let i = 0; i < plan.arms.length; i++) {
        if (!checkFast(raw, plan.arms[i], fromJson)) return false;
      }
      return true;
    }
    case 'any':
      return true;
    default:
      return false;
  }
}

function safeJsInt(
  bv: bigint,
  wantsBigInt: boolean,
  segs: Seg[],
  diags: FastDiag[],
): number | bigint | typeof FAST_TAINT {
  if (!wantsBigInt && (bv > SAFE_MAX_BIG || bv < SAFE_MIN_BIG)) {
    diags.push({
      severity: 'error',
      message: `integer ${bv.toString()} exceeds safe JS number range (2^53 - 1); use Type.BigInt()`,
      segs: segs.slice(),
      code: 'E5008',
    });
    return FAST_TAINT;
  }
  return wantsBigInt ? bv : Number(bv);
}

function validateFastPlan(
  raw: unknown,
  plan: FastPlan,
  segs: Seg[],
  diags: FastDiag[],
  fromJson: boolean,
): unknown {
  switch (plan.t) {
    case 'prim': {
      const nm = plan.name;
      if (nm === 'int') {
        if (typeof raw === 'bigint') return safeJsInt(raw, plan.wantsBigInt, segs, diags);
        if (!fromJson && typeof raw === 'number' && Number.isSafeInteger(raw)) {
          return plan.wantsBigInt ? BigInt(raw) : raw === 0 ? 0 : raw;
        }
        return fastFail(plan.tail, segs, 'expected int', 'E4001', diags);
      }
      if (nm === 'float') {
        if (typeof raw === 'number' && Number.isFinite(raw)) return Object.is(raw, -0) ? 0 : raw;
        if (typeof raw === 'bigint') {
          const nv = Number(raw);
          if (BigInt(nv) === raw && Number.isFinite(nv)) return nv;
        }
        return fastFail(plan.tail, segs, 'expected float', 'E4001', diags);
      }
      if (nm === 'bool' && typeof raw === 'boolean') return raw;
      if (nm === 'string' && typeof raw === 'string') return raw;
      if (nm === 'null' && raw === null) return raw;
      return fastFail(plan.tail, segs, `expected ${nm}`, 'E4001', diags);
    }
    case 'lit': {
      if (plan.isBigInt) {
        const bv =
          typeof raw === 'bigint'
            ? raw
            : !fromJson && typeof raw === 'number' && Number.isSafeInteger(raw)
              ? BigInt(raw)
              : undefined;
        if (bv !== undefined && bv === plan.v) return safeJsInt(bv, plan.wantsBigInt, segs, diags);
        return fastFail(plan.tail, segs, plan.failMsg, 'E4001', diags);
      }
      if (plan.isNumber) {
        const nv =
          typeof raw === 'number' ? raw : typeof raw === 'bigint' ? Number(raw) : undefined;
        if (nv === plan.v) return nv === 0 ? 0 : nv;
        return fastFail(plan.tail, segs, plan.failMsg, 'E4001', diags);
      }
      if (raw === plan.v) return raw;
      return fastFail(plan.tail, segs, plan.failMsg, 'E4001', diags);
    }
    case 'range': {
      if (plan.base === 'int') {
        if (!fromJson && typeof raw === 'number' && plan.loSafeNum !== undefined) {
          if (Number.isSafeInteger(raw)) {
            const okHi = plan.excl ? raw < plan.hiSafeNum! : raw <= plan.hiSafeNum!;
            if (raw >= plan.loSafeNum && okHi) {
              return plan.wantsBigInt ? BigInt(raw) : raw === 0 ? 0 : raw;
            }
            return fastFail(plan.tail, segs, plan.failRangeMsg, 'E4001', diags);
          }
          return fastFail(plan.tail, segs, plan.failExpectedMsg, 'E4001', diags);
        }
        let bv: bigint | undefined;
        if (typeof raw === 'bigint') bv = raw;
        else if (!fromJson && typeof raw === 'number' && Number.isSafeInteger(raw)) {
          bv = BigInt(raw);
        }
        if (bv === undefined)
          return fastFail(plan.tail, segs, plan.failExpectedMsg, 'E4001', diags);
        const okHi = plan.excl ? bv < plan.hiBig! : bv <= plan.hiBig!;
        if (bv >= plan.loBig! && okHi) return safeJsInt(bv, plan.wantsBigInt, segs, diags);
        return fastFail(plan.tail, segs, plan.failRangeMsg, 'E4001', diags);
      }
      let nv: number | undefined;
      if (typeof raw === 'number' && Number.isFinite(raw)) {
        nv = Object.is(raw, -0) ? 0 : raw;
      } else if (typeof raw === 'bigint') {
        const num = Number(raw);
        if (BigInt(num) === raw && Number.isFinite(num)) nv = num;
      }
      if (nv === undefined) return fastFail(plan.tail, segs, plan.failExpectedMsg, 'E4001', diags);
      const okHi = plan.excl ? nv < plan.hiFloat : nv <= plan.hiFloat;
      if (nv >= plan.loFloat && okHi) return nv;
      return fastFail(plan.tail, segs, plan.failRangeMsg, 'E4001', diags);
    }
    case 'pattern': {
      if (typeof raw === 'string' && plan.re.test(raw)) return raw;
      return fastFail(plan.tail, segs, plan.failMsg, 'E4001', diags);
    }
    case 'arr': {
      if (!Array.isArray(raw)) return fastFail(plan.tail, segs, 'expected array', 'E4001', diags);
      if (
        plan.lo !== undefined &&
        (raw.length < plan.lo || (plan.hi !== undefined && raw.length > plan.hi))
      ) {
        return fastFail(
          plan.tail,
          segs,
          `array size ${raw.length} outside ${plan.lo}..${plan.hi}`,
          'E4001',
          diags,
        );
      }
      const len = raw.length;
      const out: unknown[] = new Array(len);
      let outLen = 0;
      const elemPlan = plan.elem;
      const depth = segs.length;
      segs.push(0);
      for (let i = 0; i < len; i++) {
        segs[depth] = i;
        const v = validateFastPlan(raw[i], elemPlan, segs, diags, fromJson);
        if (v !== FAST_TAINT) out[outLen++] = v;
      }
      segs.pop();
      if (outLen !== len) out.length = outLen;
      return out;
    }
    case 'map': {
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
        return fastFail(plan.tail, segs, 'expected map', 'E4001', diags);
      }
      const out: Record<string, unknown> = {};
      if ((raw as any).__jobj) {
        const entries = (raw as any).entries as [string, unknown][];
        for (let i = 0; i < entries.length; i++) {
          const [k, v] = entries[i];
          if (validateFastPlan(k, plan.key, segs, diags, false) === FAST_TAINT) continue;
          segs.push(mapKey(k));
          const mv = validateFastPlan(v, plan.val, segs, diags, fromJson);
          segs.pop();
          if (mv !== FAST_TAINT) out[k] = mv;
        }
        return out;
      }
      const obj = raw as Record<string, unknown>;
      const keys = Object.keys(obj);
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i];
        const v = obj[k];
        if (v === undefined) continue;
        if (validateFastPlan(k, plan.key, segs, diags, false) === FAST_TAINT) continue;
        segs.push(mapKey(k));
        const mv = validateFastPlan(v, plan.val, segs, diags, fromJson);
        segs.pop();
        if (mv !== FAST_TAINT) out[k] = mv;
      }
      return out;
    }
    case 'rec': {
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
        diags.push({
          severity: 'error',
          message: 'expected record',
          segs: segs.slice(),
          code: 'E4001',
        });
        return FAST_TAINT;
      }
      const out: Record<string, unknown> = {};
      const members = plan.members;
      if ((raw as any).__jobj) {
        const entries = (raw as any).entries as [string, unknown][];
        const supplied = new Map<string, unknown>();
        for (let i = 0; i < entries.length; i++) {
          const [k, v] = entries[i];
          if (v !== undefined) supplied.set(k, v);
          if (!plan.declaredSet.has(k)) {
            if (plan.open) out[k] = fromJson ? coreRawToPlain(v) : v;
            else {
              segs.push(k);
              diags.push({
                severity: 'error',
                message: `undeclared member ${k} on closed record${plan.closedSuffix}`,
                segs: segs.slice(),
                code: 'E4003',
              });
              segs.pop();
            }
          }
        }
        const depth = segs.length;
        segs.push('');
        for (let i = 0; i < members.length; i++) {
          const mem = members[i];
          if (!supplied.has(mem.name)) {
            if (!mem.optional) {
              segs[depth] = mem.name;
              diags.push({
                severity: 'error',
                message: `required member ${mem.name} missing`,
                segs: segs.slice(),
                code: 'E4002',
              });
            }
            continue;
          }
          segs[depth] = mem.name;
          let resV = supplied.get(mem.name);
          let ok = true;
          const plans = mem.plans;
          for (let j = 0; j < plans.length; j++) {
            const subRes = validateFastPlan(resV, plans[j], segs, diags, fromJson);
            if (subRes === FAST_TAINT) {
              ok = false;
              break;
            }
            resV = subRes;
          }
          if (ok) out[mem.name] = resV;
        }
        segs.pop();
        return out;
      }
      const obj = raw as Record<string, unknown>;
      const isPlainObj = Object.getPrototypeOf(obj) === JIT_OBJ_PROTO;
      if (plan.open) {
        for (const k in obj) {
          if (!isPlainObj && !isOwnEnum(obj, k)) continue;
          const v = obj[k];
          if (v !== undefined && !plan.declaredSet.has(k)) {
            const pv = fromJson ? coreRawToPlain(v) : v;
            if (k === '__proto__') {
              Object.defineProperty(out, k, {
                value: pv,
                enumerable: true,
                configurable: true,
                writable: true,
              });
            } else {
              out[k] = pv;
            }
          }
        }
      }
      const depth = segs.length;
      segs.push('');
      let presentDeclared = 0;
      for (let i = 0; i < members.length; i++) {
        const mem = members[i];
        let rawV: unknown;
        let has = false;
        if (isPlainObj && !isUnsafeProtoKey(mem.name)) {
          rawV = obj[mem.name];
          if (rawV !== undefined) has = true;
        } else if (isOwnEnum(obj, mem.name)) {
          rawV = obj[mem.name];
          if (rawV !== undefined) has = true;
        }
        if (!has) {
          if (!mem.optional) {
            segs[depth] = mem.name;
            diags.push({
              severity: 'error',
              message: `required member ${mem.name} missing`,
              segs: segs.slice(),
              code: 'E4002',
            });
          }
          continue;
        }
        presentDeclared++;
        segs[depth] = mem.name;
        const plans = mem.plans;
        if (plans.length === 1) {
          const subRes = validateFastPlan(rawV, plans[0], segs, diags, fromJson);
          if (subRes !== FAST_TAINT) out[mem.name] = subRes;
        } else {
          let resV = rawV;
          let ok = true;
          for (let j = 0; j < plans.length; j++) {
            const subRes = validateFastPlan(resV, plans[j], segs, diags, fromJson);
            if (subRes === FAST_TAINT) {
              ok = false;
              break;
            }
            resV = subRes;
          }
          if (ok) out[mem.name] = resV;
        }
      }
      if (!plan.open) {
        let keyCount = 0;
        for (const k in obj) {
          if (isPlainObj || isOwnEnum(obj, k)) keyCount++;
        }
        if (keyCount !== presentDeclared) {
          const checkKeys = Object.keys(obj);
          for (let i = 0; i < checkKeys.length; i++) {
            const k = checkKeys[i];
            if (!plan.declaredSet.has(k) && obj[k] !== undefined) {
              segs[depth] = k;
              diags.push({
                severity: 'error',
                message: `undeclared member ${k} on closed record${plan.closedSuffix}`,
                segs: segs.slice(),
                code: 'E4003',
              });
            }
          }
        }
      }
      segs.pop();
      return out;
    }
    case 'union': {
      const isObjLike = raw !== null && typeof raw === 'object' && !Array.isArray(raw);
      if (isObjLike && plan.leaves.length > 0) {
        const leafPlan = routeLeafPlan(
          raw as Record<string, unknown>,
          Boolean((raw as any).__jobj),
          plan.leaves,
          plan.topDiscNames,
          plan.singleDisc,
        );
        if (leafPlan) return validateFastPlan(raw, leafPlan, segs, diags, fromJson);
        return fastFail(plan.tail, segs, 'no union arm matches discriminant', 'E4001', diags);
      }
      const arms = plan.arms;
      for (let i = 0; i < arms.length; i++) {
        if (fastArmMatches(raw, arms[i])) {
          return validateFastPlan(raw, arms[i].plan, segs, diags, fromJson);
        }
      }
      return fastFail(plan.tail, segs, 'no union arm matches', 'E4001', diags);
    }
    case 'isect': {
      let out = raw;
      for (let i = 0; i < plan.arms.length; i++) {
        const v = validateFastPlan(raw, plan.arms[i], segs, diags, fromJson);
        if (v === FAST_TAINT) return FAST_TAINT;
        out = v;
      }
      return out;
    }
    case 'any':
      return raw;
    case 'other':
      return fastFail(plan.tail, segs, `unsupported fast type ${plan.kindName}`, 'E4001', diags);
  }
}

function cmpFastDiags(a: FastDiag, b: FastDiag): number {
  const c = cmpPath(a.segs, b.segs);
  if (c !== 0) return c;
  const ia = a.id ?? '';
  const ib = b.id ?? '';
  return ia < ib ? -1 : ia > ib ? 1 : 0;
}

function fastDiagToSchemaIssue(d: FastDiag): SchemaIssue {
  const path: (string | number)[] = new Array(d.segs.length);
  for (let i = 0; i < d.segs.length; i++) path[i] = segText(d.segs[i]);
  return {
    ...(d.code !== undefined ? { code: d.code } : {}),
    ...(d.id !== undefined ? { id: d.id } : {}),
    severity: d.severity,
    message: d.message,
    path,
    decl_path: d.segs.length === 0 ? '$' : pathStr(['$', ...d.segs]),
  };
}

const JIT_OBJ_PROTO = Object.prototype;
const JIT_IDENT_RE = /^[A-Za-z_$][A-Za-z0-9_$]*$/;

function isUnsafeProtoKey(key: string): boolean {
  return key === '__proto__' || key in JIT_OBJ_PROTO;
}

function jitPropExpr(objExpr: string, key: string): string {
  if (key !== '__proto__' && JIT_IDENT_RE.test(key)) return `${objExpr}.${key}`;
  return `${objExpr}[${JSON.stringify(key)}]`;
}

function jitIsExactBigFloat(bv: bigint): boolean {
  const n = Number(bv);
  return Number.isFinite(n) && BigInt(n) === bv;
}

function jitCheckClosedExtra(obj: Record<string, unknown>, declared: Set<string>): boolean {
  for (const k in obj) {
    if (!declared.has(k) && obj[k] !== undefined) return false;
  }
  return true;
}

function jitInitOpenExtras(
  obj: Record<string, unknown>,
  declared: Set<string>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const k in obj) {
    const v = obj[k];
    if (v !== undefined && !declared.has(k)) {
      if (k === '__proto__') {
        Object.defineProperty(out, k, {
          value: v,
          enumerable: true,
          configurable: true,
          writable: true,
        });
      } else {
        out[k] = v;
      }
    }
  }
  return out;
}

function hasFastPlanCycleOrUnsupported(plan: FastPlan, active: Set<FastPlan>): boolean {
  if (plan.t === 'other') return true;
  if (active.has(plan)) return true;
  active.add(plan);
  let bad = false;
  switch (plan.t) {
    case 'arr':
      bad = hasFastPlanCycleOrUnsupported(plan.elem, active);
      break;
    case 'map':
      bad =
        hasFastPlanCycleOrUnsupported(plan.key, active) ||
        hasFastPlanCycleOrUnsupported(plan.val, active);
      break;
    case 'rec':
      for (const mem of plan.members) {
        if (mem.name === '__proto__') {
          bad = true;
          break;
        }
        for (const p of mem.plans) {
          if (hasFastPlanCycleOrUnsupported(p, active)) {
            bad = true;
            break;
          }
        }
        if (bad) break;
      }
      break;
    case 'union':
      for (const leaf of plan.leaves) {
        if (hasFastPlanCycleOrUnsupported(leaf.plan, active)) {
          bad = true;
          break;
        }
      }
      if (!bad) {
        for (const arm of plan.arms) {
          if (hasFastPlanCycleOrUnsupported(arm.plan, active)) {
            bad = true;
            break;
          }
        }
      }
      break;
    case 'isect':
      for (const arm of plan.arms) {
        if (hasFastPlanCycleOrUnsupported(arm, active)) {
          bad = true;
          break;
        }
      }
      break;
    default:
      break;
  }
  active.delete(plan);
  return bad;
}

function compileFastJit(plan: FastPlan):
  | {
      check: (v: unknown) => boolean;
      parse: (v: unknown) => unknown;
    }
  | undefined {
  if (hasFastPlanCycleOrUnsupported(plan, new Set())) return undefined;
  const regexes: RegExp[] = [];
  const sets: Set<string>[] = [];
  const subPlans: FastPlan[] = [];
  const capReg = (re: RegExp): number => {
    regexes.push(re);
    return regexes.length - 1;
  };
  const capSet = (s: Set<string>): number => {
    sets.push(s);
    return sets.length - 1;
  };
  const capPlan = (p: FastPlan): number => {
    subPlans.push(p);
    return subPlans.length - 1;
  };
  let nextId = 0;
  const uid = (p: string): string => `${p}_${nextId++}`;

  const emitCheckStmt = (
    p: FastPlan,
    valExpr: string,
    failStmt: string,
    lines: string[],
    knownPlainObj = false,
  ): void => {
    switch (p.t) {
      case 'prim': {
        const nm = p.name;
        if (nm === 'string') {
          lines.push(`if (typeof ${valExpr} !== 'string') ${failStmt}`);
        } else if (nm === 'bool') {
          lines.push(`if (typeof ${valExpr} !== 'boolean') ${failStmt}`);
        } else if (nm === 'null') {
          lines.push(`if (${valExpr} !== null) ${failStmt}`);
        } else if (nm === 'int') {
          const bigCond = p.wantsBigInt
            ? 'true'
            : `(${valExpr} <= _maxBig && ${valExpr} >= _minBig)`;
          lines.push(
            `if (!((typeof ${valExpr} === 'number' && _isSafeInt(${valExpr})) || (typeof ${valExpr} === 'bigint' && ${bigCond}))) ${failStmt}`,
          );
        } else if (nm === 'float') {
          lines.push(
            `if (!((typeof ${valExpr} === 'number' && _isFinite(${valExpr})) || (typeof ${valExpr} === 'bigint' && _isExactBigFloat(${valExpr})))) ${failStmt}`,
          );
        } else {
          lines.push(failStmt);
        }
        return;
      }
      case 'lit': {
        if (p.isBigInt) {
          const pIdx = capPlan(p);
          lines.push(`if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
        } else if (p.isNumber) {
          const nLit = JSON.stringify(p.v);
          lines.push(
            `if (!(typeof ${valExpr} === 'number' ? ${valExpr} === ${nLit} : (typeof ${valExpr} === 'bigint' && Number(${valExpr}) === ${nLit}))) ${failStmt}`,
          );
        } else {
          lines.push(`if (${valExpr} !== ${JSON.stringify(p.v)}) ${failStmt}`);
        }
        return;
      }
      case 'range': {
        if (p.base === 'int' && p.loSafeNum !== undefined && p.hiSafeNum !== undefined) {
          const hiCmp = p.excl ? `${valExpr} < ${p.hiSafeNum}` : `${valExpr} <= ${p.hiSafeNum}`;
          const pIdx = capPlan(p);
          lines.push(
            `if (!(typeof ${valExpr} === 'number' ? (_isSafeInt(${valExpr}) && ${valExpr} >= ${p.loSafeNum} && ${hiCmp}) : _cf(${valExpr}, _plans[${pIdx}], false))) ${failStmt}`,
          );
          return;
        }
        if (p.base === 'float') {
          const nv = uid('nv');
          const hiCmp = p.excl ? `${nv} < ${p.hiFloat}` : `${nv} <= ${p.hiFloat}`;
          const pIdx = capPlan(p);
          lines.push(`if (typeof ${valExpr} === 'number' && _isFinite(${valExpr})) {`);
          lines.push(`  const ${nv} = ${valExpr} === 0 ? 0 : ${valExpr};`);
          lines.push(`  if (!(${nv} >= ${p.loFloat} && ${hiCmp})) ${failStmt}`);
          lines.push(`} else if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
          return;
        }
        const pIdx = capPlan(p);
        lines.push(`if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
        return;
      }
      case 'pattern': {
        const rIdx = capReg(p.re);
        lines.push(
          `if (typeof ${valExpr} !== 'string' || !_res[${rIdx}].test(${valExpr})) ${failStmt}`,
        );
        return;
      }
      case 'arr': {
        const lenV = uid('len');
        const idxV = uid('i');
        const elV = uid('el');
        lines.push(`if (!_isArr(${valExpr})) ${failStmt}`);
        if (p.lo !== undefined) {
          const hiCond = p.hi !== undefined ? ` || ${lenV} > ${p.hi}` : '';
          lines.push(`const ${lenV} = ${valExpr}.length;`);
          lines.push(`if (${lenV} < ${p.lo}${hiCond}) ${failStmt}`);
        } else {
          lines.push(`const ${lenV} = ${valExpr}.length;`);
        }
        lines.push(`for (let ${idxV} = 0; ${idxV} < ${lenV}; ${idxV}++) {`);
        lines.push(`  const ${elV} = ${valExpr}[${idxV}];`);
        const innerLines: string[] = [];
        emitCheckStmt(p.elem, elV, failStmt, innerLines);
        for (const l of innerLines) lines.push(`  ${l}`);
        lines.push('}');
        return;
      }
      case 'map': {
        const kV = uid('mk');
        const mvV = uid('mv');
        const indent = knownPlainObj ? '' : '  ';
        if (!knownPlainObj) {
          const pIdx = capPlan(p);
          lines.push(
            `if (${valExpr} === null || typeof ${valExpr} !== 'object' || _isArr(${valExpr})) ${failStmt}`,
          );
          lines.push(`if (_getProto(${valExpr}) !== _objProto) {`);
          lines.push(`  if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
          lines.push('} else {');
        }
        lines.push(`${indent}for (const ${kV} in ${valExpr}) {`);
        lines.push(`${indent}  const ${mvV} = ${valExpr}[${kV}];`);
        lines.push(`${indent}  if (${mvV} === undefined) continue;`);
        const kLines: string[] = [];
        emitCheckStmt(p.key, kV, failStmt, kLines);
        emitCheckStmt(p.val, mvV, failStmt, kLines);
        for (const l of kLines) lines.push(`${indent}  ${l}`);
        lines.push(`${indent}}`);
        if (!knownPlainObj) lines.push('}');
        return;
      }
      case 'rec': {
        const indent = knownPlainObj ? '' : '  ';
        if (!knownPlainObj) {
          const pIdx = capPlan(p);
          lines.push(
            `if (${valExpr} === null || typeof ${valExpr} !== 'object' || _isArr(${valExpr})) ${failStmt}`,
          );
          lines.push(`if (_getProto(${valExpr}) !== _objProto) {`);
          lines.push(`  if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
          lines.push('} else {');
        }
        const hasOpt = p.members.some((m) => m.optional);
        const trackPresent = !p.open && hasOpt;
        const presV = trackPresent ? uid('pres') : '';
        if (trackPresent) lines.push(`${indent}let ${presV} = 0;`);
        for (const mem of p.members) {
          const mv = uid('mv');
          const kJson = JSON.stringify(mem.name);
          const propRead = isUnsafeProtoKey(mem.name)
            ? `(_isOwnEnum(${valExpr}, ${kJson}) ? ${valExpr}[${kJson}] : undefined)`
            : jitPropExpr(valExpr, mem.name);
          lines.push(`${indent}const ${mv} = ${propRead};`);
          if (mem.optional) {
            lines.push(`${indent}if (${mv} !== undefined) {`);
            if (trackPresent) lines.push(`${indent}  ${presV}++;`);
            const subLines: string[] = [];
            for (const subP of mem.plans) emitCheckStmt(subP, mv, failStmt, subLines);
            for (const l of subLines) lines.push(`${indent}  ${l}`);
            lines.push(`${indent}}`);
          } else {
            lines.push(`${indent}if (${mv} === undefined) ${failStmt}`);
            const subLines: string[] = [];
            for (const subP of mem.plans) emitCheckStmt(subP, mv, failStmt, subLines);
            for (const l of subLines) lines.push(`${indent}${l}`);
          }
        }
        if (!p.open) {
          const sIdx = capSet(p.declaredSet);
          const kcV = uid('kc');
          const keyIter = uid('k');
          const expectedCount = trackPresent ? presV : String(p.members.length);
          lines.push(`${indent}let ${kcV} = 0;`);
          lines.push(`${indent}for (const ${keyIter} in ${valExpr}) ${kcV}++;`);
          lines.push(
            `${indent}if (${kcV} !== ${expectedCount} && !_closedExtraOk(${valExpr}, _sets[${sIdx}])) ${failStmt}`,
          );
        }
        if (!knownPlainObj) lines.push('}');
        return;
      }
      case 'union': {
        const pIdx = capPlan(p);
        const sd = p.singleDisc;
        if (
          p.leaves.length > 0 &&
          sd &&
          !sd.hasBigInt &&
          Array.from(sd.byLit.keys()).every(
            (k) => typeof k === 'string' || typeof k === 'number' || typeof k === 'boolean',
          )
        ) {
          const dv = uid('dv');
          const kJson = JSON.stringify(sd.field);
          const propRead = isUnsafeProtoKey(sd.field)
            ? `(_isOwnEnum(${valExpr}, ${kJson}) ? ${valExpr}[${kJson}] : undefined)`
            : jitPropExpr(valExpr, sd.field);
          const armGroups = new Map<FastPlan, unknown[]>();
          for (const [lit, leafP] of sd.byLit) {
            let grp = armGroups.get(leafP);
            if (!grp) {
              grp = [];
              armGroups.set(leafP, grp);
            }
            grp.push(lit);
          }
          const emitSwitch = (ind: string): void => {
            lines.push(`${ind}const ${dv} = ${propRead};`);
            lines.push(`${ind}switch (${dv}) {`);
            for (const [leafP, lits] of armGroups) {
              for (const lit of lits) lines.push(`${ind}  case ${JSON.stringify(lit)}:`);
              lines.push(`${ind}  {`);
              const subLines: string[] = [];
              emitCheckStmt(leafP, valExpr, failStmt, subLines, true);
              for (const l of subLines) lines.push(`${ind}    ${l}`);
              lines.push(`${ind}    break;`);
              lines.push(`${ind}  }`);
            }
            lines.push(`${ind}  default: ${failStmt}`);
            lines.push(`${ind}}`);
          };
          if (knownPlainObj) {
            emitSwitch('');
          } else {
            lines.push(
              `if (${valExpr} !== null && typeof ${valExpr} === 'object' && !_isArr(${valExpr})) {`,
            );
            lines.push(`  if (_getProto(${valExpr}) !== _objProto) {`);
            lines.push(`    if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
            lines.push('  } else {');
            emitSwitch('    ');
            lines.push('  }');
            lines.push('} else {');
            if (p.arms.some((a) => a.kindTag !== 'rec')) {
              lines.push(`  if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
            } else {
              lines.push(`  ${failStmt}`);
            }
            lines.push('}');
          }
          return;
        }
        if (p.leaves.length > 0) {
          lines.push(`if (!_cf(${valExpr}, _plans[${pIdx}], false)) ${failStmt}`);
          return;
        }
        const okV = uid('uok');
        lines.push(`let ${okV} = false;`);
        const emitArmBranch = (idx: number): void => {
          if (idx >= p.arms.length) return;
          const arm = p.arms[idx];
          const cond = emitArmCond(arm, valExpr);
          const armOk = uid('aok');
          const subFail = `{ ${armOk} = false; break; }`;
          lines.push(`${idx === 0 ? 'if' : 'else if'} (${cond}) {`);
          lines.push(`  let ${armOk} = true;`);
          lines.push('  do {');
          const subLines: string[] = [];
          emitCheckStmt(arm.plan, valExpr, subFail, subLines);
          for (const l of subLines) lines.push(`    ${l}`);
          lines.push('  } while (false);');
          lines.push(`  ${okV} = ${armOk};`);
          lines.push('}');
          if (idx + 1 < p.arms.length) emitArmBranch(idx + 1);
        };
        if (p.arms.length > 0) emitArmBranch(0);
        lines.push(`if (!${okV}) ${failStmt}`);
        return;
      }
      case 'isect': {
        for (const arm of p.arms) {
          emitCheckStmt(arm, valExpr, failStmt, lines, knownPlainObj);
        }
        return;
      }
      case 'any':
      default:
        return;
    }
  };

  const emitArmCond = (arm: FastUnionArm, valExpr: string): string => {
    switch (arm.kindTag) {
      case 'int':
      case 'range_int':
        return `(typeof ${valExpr} === 'bigint' || (typeof ${valExpr} === 'number' && _isSafeInt(${valExpr})))`;
      case 'float':
      case 'range_float':
        return `(typeof ${valExpr} === 'number' && _isFinite(${valExpr}))`;
      case 'bool':
        return `typeof ${valExpr} === 'boolean'`;
      case 'string':
      case 'pattern':
        return `typeof ${valExpr} === 'string'`;
      case 'null':
        return `${valExpr} === null`;
      case 'lit':
        if (arm.isBigIntLit) {
          const litStr = `${String(arm.litVal)}n`;
          return `(${valExpr} === ${litStr} || (typeof ${valExpr} === 'number' && _isSafeInt(${valExpr}) && BigInt(${valExpr}) === ${litStr}))`;
        }
        return `${valExpr} === ${JSON.stringify(arm.litVal)}`;
      case 'arr':
        return `_isArr(${valExpr})`;
      case 'rec':
        return `(${valExpr} !== null && typeof ${valExpr} === 'object' && !_isArr(${valExpr}))`;
      case 'other':
        return 'true';
    }
  };

  const emitParseExpr = (
    p: FastPlan,
    valExpr: string,
    outVar: string,
    lines: string[],
    knownPlainObj = false,
  ): void => {
    switch (p.t) {
      case 'prim': {
        const nm = p.name;
        if (nm === 'string') {
          lines.push(`if (typeof ${valExpr} !== 'string') return _T;`);
          lines.push(`${outVar} = ${valExpr};`);
        } else if (nm === 'bool') {
          lines.push(`if (typeof ${valExpr} !== 'boolean') return _T;`);
          lines.push(`${outVar} = ${valExpr};`);
        } else if (nm === 'null') {
          lines.push(`if (${valExpr} !== null) return _T;`);
          lines.push(`${outVar} = null;`);
        } else if (nm === 'int') {
          if (p.wantsBigInt) {
            lines.push(`if (typeof ${valExpr} === 'bigint') { ${outVar} = ${valExpr}; }`);
            lines.push(
              `else if (typeof ${valExpr} === 'number' && _isSafeInt(${valExpr})) { ${outVar} = BigInt(${valExpr}); }`,
            );
            lines.push('else return _T;');
          } else {
            lines.push(
              `if (typeof ${valExpr} === 'number' && _isSafeInt(${valExpr})) { ${outVar} = ${valExpr} === 0 ? 0 : ${valExpr}; }`,
            );
            lines.push(
              `else if (typeof ${valExpr} === 'bigint' && ${valExpr} <= _maxBig && ${valExpr} >= _minBig) { ${outVar} = Number(${valExpr}); }`,
            );
            lines.push('else return _T;');
          }
        } else if (nm === 'float') {
          lines.push(
            `if (typeof ${valExpr} === 'number' && _isFinite(${valExpr})) { ${outVar} = ${valExpr} === 0 ? 0 : ${valExpr}; }`,
          );
          lines.push(
            `else if (typeof ${valExpr} === 'bigint' && _isExactBigFloat(${valExpr})) { ${outVar} = Number(${valExpr}); }`,
          );
          lines.push('else return _T;');
        } else {
          lines.push('return _T;');
        }
        return;
      }
      case 'lit': {
        if (p.isBigInt) {
          lines.push('return _T;');
        } else if (p.isNumber) {
          const nLit = JSON.stringify(p.v);
          lines.push(
            `if (typeof ${valExpr} === 'number' && ${valExpr} === ${nLit}) { ${outVar} = ${valExpr} === 0 ? 0 : ${valExpr}; }`,
          );
          lines.push(
            `else if (typeof ${valExpr} === 'bigint' && Number(${valExpr}) === ${nLit}) { ${outVar} = Number(${valExpr}); }`,
          );
          lines.push('else return _T;');
        } else {
          lines.push(`if (${valExpr} !== ${JSON.stringify(p.v)}) return _T;`);
          lines.push(`${outVar} = ${valExpr};`);
        }
        return;
      }
      case 'range': {
        if (p.base === 'int' && p.loSafeNum !== undefined && p.hiSafeNum !== undefined) {
          const hiCmp = p.excl ? `${valExpr} < ${p.hiSafeNum}` : `${valExpr} <= ${p.hiSafeNum}`;
          lines.push(
            `if (typeof ${valExpr} === 'number' && _isSafeInt(${valExpr}) && ${valExpr} >= ${p.loSafeNum} && ${hiCmp}) {`,
          );
          lines.push(
            `  ${outVar} = ${p.wantsBigInt ? `BigInt(${valExpr})` : `${valExpr} === 0 ? 0 : ${valExpr}`};`,
          );
          lines.push('} else return _T;');
          return;
        }
        if (p.base === 'float') {
          const nv = uid('nv');
          const hiCmp = p.excl ? `${nv} < ${p.hiFloat}` : `${nv} <= ${p.hiFloat}`;
          lines.push(`if (typeof ${valExpr} === 'number' && _isFinite(${valExpr})) {`);
          lines.push(`  const ${nv} = ${valExpr} === 0 ? 0 : ${valExpr};`);
          lines.push(`  if (!(${nv} >= ${p.loFloat} && ${hiCmp})) return _T;`);
          lines.push(`  ${outVar} = ${nv};`);
          lines.push('} else return _T;');
          return;
        }
        lines.push('return _T;');
        return;
      }
      case 'pattern': {
        const rIdx = capReg(p.re);
        lines.push(
          `if (typeof ${valExpr} !== 'string' || !_res[${rIdx}].test(${valExpr})) return _T;`,
        );
        lines.push(`${outVar} = ${valExpr};`);
        return;
      }
      case 'arr': {
        const lenV = uid('len');
        const arrV = uid('arr');
        const idxV = uid('i');
        const elV = uid('el');
        const elOutV = uid('eo');
        lines.push(`if (!_isArr(${valExpr})) return _T;`);
        lines.push(`const ${lenV} = ${valExpr}.length;`);
        if (p.lo !== undefined) {
          const hiCond = p.hi !== undefined ? ` || ${lenV} > ${p.hi}` : '';
          lines.push(`if (${lenV} < ${p.lo}${hiCond}) return _T;`);
        }
        lines.push(`const ${arrV} = new Array(${lenV});`);
        lines.push(`for (let ${idxV} = 0; ${idxV} < ${lenV}; ${idxV}++) {`);
        lines.push(`  const ${elV} = ${valExpr}[${idxV}];`);
        lines.push(`  let ${elOutV};`);
        const innerLines: string[] = [];
        emitParseExpr(p.elem, elV, elOutV, innerLines);
        for (const l of innerLines) lines.push(`  ${l}`);
        lines.push(`  ${arrV}[${idxV}] = ${elOutV};`);
        lines.push('}');
        lines.push(`${outVar} = ${arrV};`);
        return;
      }
      case 'map': {
        const outMapV = uid('mp');
        const kV = uid('mk');
        const mvV = uid('mv');
        const mvOutV = uid('mo');
        const kOutV = uid('ko');
        if (!knownPlainObj) {
          lines.push(
            `if (${valExpr} === null || typeof ${valExpr} !== 'object' || _isArr(${valExpr}) || _getProto(${valExpr}) !== _objProto) return _T;`,
          );
        }
        lines.push(`const ${outMapV} = {};`);
        lines.push(`for (const ${kV} in ${valExpr}) {`);
        lines.push(`  const ${mvV} = ${valExpr}[${kV}];`);
        lines.push(`  if (${mvV} === undefined) continue;`);
        if (!(p.key.t === 'prim' && p.key.name === 'string')) {
          lines.push(`  let ${kOutV};`);
          const kLines: string[] = [];
          emitParseExpr(p.key, kV, kOutV, kLines);
          for (const l of kLines) lines.push(`  ${l}`);
        }
        lines.push(`  let ${mvOutV};`);
        const vLines: string[] = [];
        emitParseExpr(p.val, mvV, mvOutV, vLines);
        for (const l of vLines) lines.push(`  ${l}`);
        lines.push(`  ${outMapV}[${kV}] = ${mvOutV};`);
        lines.push('}');
        lines.push(`${outVar} = ${outMapV};`);
        return;
      }
      case 'rec': {
        if (!knownPlainObj) {
          lines.push(
            `if (${valExpr} === null || typeof ${valExpr} !== 'object' || _isArr(${valExpr}) || _getProto(${valExpr}) !== _objProto) return _T;`,
          );
        }
        const hasOpt = p.members.some((m) => m.optional);
        const presV = hasOpt ? uid('pres') : '';
        if (hasOpt) lines.push(`let ${presV} = 0;`);
        const outVars: string[] = [];
        for (const mem of p.members) {
          const mv = uid('mv');
          const pv = uid('pv');
          outVars.push(pv);
          const kJson = JSON.stringify(mem.name);
          const propRead = isUnsafeProtoKey(mem.name)
            ? `(_isOwnEnum(${valExpr}, ${kJson}) ? ${valExpr}[${kJson}] : undefined)`
            : jitPropExpr(valExpr, mem.name);
          lines.push(`const ${mv} = ${propRead};`);
          if (mem.optional) {
            lines.push(`let ${pv} = undefined;`);
            lines.push(`if (${mv} !== undefined) {`);
            lines.push(`  ${presV}++;`);
            if (mem.plans.length === 1) {
              const subLines: string[] = [];
              emitParseExpr(mem.plans[0], mv, pv, subLines);
              for (const l of subLines) lines.push(`  ${l}`);
            } else {
              const curV = uid('cur');
              lines.push(`  let ${curV} = ${mv};`);
              for (const subP of mem.plans) {
                const subLines: string[] = [];
                emitParseExpr(subP, curV, curV, subLines);
                for (const l of subLines) lines.push(`  ${l}`);
              }
              lines.push(`  ${pv} = ${curV};`);
            }
            lines.push('}');
          } else {
            lines.push(`if (${mv} === undefined) return _T;`);
            if (hasOpt) lines.push(`${presV}++;`);
            lines.push(`let ${pv};`);
            if (mem.plans.length === 1) {
              emitParseExpr(mem.plans[0], mv, pv, lines);
            } else {
              const curV = uid('cur');
              lines.push(`let ${curV} = ${mv};`);
              for (const subP of mem.plans) {
                emitParseExpr(subP, curV, curV, lines);
              }
              lines.push(`${pv} = ${curV};`);
            }
          }
        }
        const sIdx = capSet(p.declaredSet);
        const kcV = uid('kc');
        const keyIter = uid('k');
        const expectedCount = hasOpt ? presV : String(p.members.length);
        if (!p.open) {
          lines.push(`let ${kcV} = 0;`);
          lines.push(`for (const ${keyIter} in ${valExpr}) ${kcV}++;`);
          lines.push(
            `if (${kcV} !== ${expectedCount} && !_closedExtraOk(${valExpr}, _sets[${sIdx}])) return _T;`,
          );
          if (!hasOpt) {
            const fields = p.members.map((m, i) => {
              const keyTok = isUnsafeProtoKey(m.name)
                ? `[${JSON.stringify(m.name)}]`
                : JSON.stringify(m.name);
              return `${keyTok}: ${outVars[i]}`;
            });
            lines.push(`${outVar} = { ${fields.join(', ')} };`);
          } else {
            const objV = uid('ro');
            lines.push(`const ${objV} = {};`);
            for (let i = 0; i < p.members.length; i++) {
              const m = p.members[i];
              const tgt = jitPropExpr(objV, m.name);
              if (m.optional)
                lines.push(`if (${outVars[i]} !== undefined) ${tgt} = ${outVars[i]};`);
              else lines.push(`${tgt} = ${outVars[i]};`);
            }
            lines.push(`${outVar} = ${objV};`);
          }
        } else if (!hasOpt) {
          const objV = uid('ro');
          const hasUnsafeMember = p.members.some((m) => isUnsafeProtoKey(m.name));
          const huV = uid('hu');
          lines.push(`let ${kcV} = 0;`);
          lines.push(`let ${huV} = ${hasUnsafeMember ? 'true' : 'false'};`);
          lines.push(`for (const ${keyIter} in ${valExpr}) {`);
          lines.push(`  ${kcV}++;`);
          lines.push(
            `  if (${valExpr}[${keyIter}] === undefined || ${keyIter} === '__proto__') ${huV} = true;`,
          );
          lines.push('}');
          lines.push(`if (${kcV} === ${expectedCount}) {`);
          const fields = p.members.map((m, i) => {
            const keyTok = isUnsafeProtoKey(m.name)
              ? `[${JSON.stringify(m.name)}]`
              : JSON.stringify(m.name);
            return `${keyTok}: ${outVars[i]}`;
          });
          lines.push(`  ${outVar} = { ${fields.join(', ')} };`);
          lines.push(`} else if (!${huV}) {`);
          const spreadFields = p.members.map((m, i) => `${JSON.stringify(m.name)}: ${outVars[i]}`);
          lines.push(`  ${outVar} = { ...${valExpr}, ${spreadFields.join(', ')} };`);
          lines.push('} else {');
          lines.push(`  const ${objV} = _initOpenExtras(${valExpr}, _sets[${sIdx}]);`);
          for (let i = 0; i < p.members.length; i++) {
            const m = p.members[i];
            if (isUnsafeProtoKey(m.name)) {
              lines.push(
                `  Object.defineProperty(${objV}, ${JSON.stringify(m.name)}, { value: ${outVars[i]}, enumerable: true, configurable: true, writable: true });`,
              );
            } else {
              lines.push(`  ${jitPropExpr(objV, m.name)} = ${outVars[i]};`);
            }
          }
          lines.push(`  ${outVar} = ${objV};`);
          lines.push('}');
        } else {
          const objV = uid('ro');
          lines.push(`let ${kcV} = 0;`);
          lines.push(`for (const ${keyIter} in ${valExpr}) ${kcV}++;`);
          lines.push(`if (${kcV} === ${expectedCount}) {`);
          lines.push(`  const ${objV} = {};`);
          for (let i = 0; i < p.members.length; i++) {
            const m = p.members[i];
            const tgt = jitPropExpr(objV, m.name);
            lines.push(`  if (${outVars[i]} !== undefined) ${tgt} = ${outVars[i]};`);
          }
          lines.push(`  ${outVar} = ${objV};`);
          lines.push('} else {');
          lines.push(`  const ${objV} = _initOpenExtras(${valExpr}, _sets[${sIdx}]);`);
          for (let i = 0; i < p.members.length; i++) {
            const m = p.members[i];
            const tgt = jitPropExpr(objV, m.name);
            if (m.optional)
              lines.push(`  if (${outVars[i]} !== undefined) ${tgt} = ${outVars[i]};`);
            else lines.push(`  ${tgt} = ${outVars[i]};`);
          }
          lines.push(`  ${outVar} = ${objV};`);
          lines.push('}');
        }
        return;
      }
      case 'union': {
        const sd = p.singleDisc;
        if (
          p.leaves.length > 0 &&
          sd &&
          !sd.hasBigInt &&
          Array.from(sd.byLit.keys()).every(
            (k) => typeof k === 'string' || typeof k === 'number' || typeof k === 'boolean',
          )
        ) {
          const dv = uid('dv');
          const kJson = JSON.stringify(sd.field);
          const propRead = isUnsafeProtoKey(sd.field)
            ? `(_isOwnEnum(${valExpr}, ${kJson}) ? ${valExpr}[${kJson}] : undefined)`
            : jitPropExpr(valExpr, sd.field);
          const armGroups = new Map<FastPlan, unknown[]>();
          for (const [lit, leafP] of sd.byLit) {
            let grp = armGroups.get(leafP);
            if (!grp) {
              grp = [];
              armGroups.set(leafP, grp);
            }
            grp.push(lit);
          }
          const emitSwitch = (ind: string): void => {
            lines.push(`${ind}const ${dv} = ${propRead};`);
            lines.push(`${ind}switch (${dv}) {`);
            for (const [leafP, lits] of armGroups) {
              for (const lit of lits) lines.push(`${ind}  case ${JSON.stringify(lit)}:`);
              lines.push(`${ind}  {`);
              const subLines: string[] = [];
              emitParseExpr(leafP, valExpr, outVar, subLines, true);
              for (const l of subLines) lines.push(`${ind}    ${l}`);
              lines.push(`${ind}    break;`);
              lines.push(`${ind}  }`);
            }
            lines.push(`${ind}  default: return _T;`);
            lines.push(`${ind}}`);
          };
          if (knownPlainObj) {
            emitSwitch('');
          } else {
            lines.push(
              `if (${valExpr} !== null && typeof ${valExpr} === 'object' && !_isArr(${valExpr}) && _getProto(${valExpr}) === _objProto) {`,
            );
            emitSwitch('  ');
            lines.push('} else {');
            const nonRecArms = p.arms.filter((a) => a.kindTag !== 'rec');
            if (nonRecArms.length > 0) {
              for (let i = 0; i < nonRecArms.length; i++) {
                const arm = nonRecArms[i];
                const cond = emitArmCond(arm, valExpr);
                lines.push(`  ${i === 0 ? 'if' : 'else if'} (${cond}) {`);
                const subLines: string[] = [];
                emitParseExpr(arm.plan, valExpr, outVar, subLines);
                for (const l of subLines) lines.push(`    ${l}`);
                lines.push('  }');
              }
              lines.push('  else { return _T; }');
            } else {
              lines.push('  return _T;');
            }
            lines.push('}');
          }
          return;
        }
        if (p.leaves.length > 0) {
          lines.push('return _T;');
          return;
        }
        for (let i = 0; i < p.arms.length; i++) {
          const arm = p.arms[i];
          const cond = emitArmCond(arm, valExpr);
          lines.push(`${i === 0 ? 'if' : 'else if'} (${cond}) {`);
          const subLines: string[] = [];
          emitParseExpr(arm.plan, valExpr, outVar, subLines);
          for (const l of subLines) lines.push(`  ${l}`);
          lines.push('}');
        }
        lines.push('else { return _T; }');
        return;
      }
      case 'isect': {
        lines.push(`${outVar} = ${valExpr};`);
        for (const arm of p.arms) {
          const tmp = uid('iso');
          lines.push(`let ${tmp};`);
          emitParseExpr(arm, valExpr, tmp, lines, knownPlainObj);
          lines.push(`${outVar} = ${tmp};`);
        }
        return;
      }
      case 'any': {
        lines.push(`${outVar} = ${valExpr};`);
        return;
      }
      default:
        lines.push('return _T;');
    }
  };

  try {
    const checkLines: string[] = [];
    emitCheckStmt(plan, 'v', 'return false;', checkLines);
    checkLines.push('return true;');
    const parseLines: string[] = ['let _out;'];
    emitParseExpr(plan, 'v', '_out', parseLines);
    parseLines.push('return _out;');

    const checkFnFactory = new Function(
      '_isArr',
      '_isSafeInt',
      '_isFinite',
      '_maxBig',
      '_minBig',
      '_isExactBigFloat',
      '_objProto',
      '_getProto',
      '_isOwnEnum',
      '_closedExtraOk',
      '_cf',
      '_res',
      '_sets',
      '_plans',
      `return function jitCheck(v) {\n${checkLines.join('\n')}\n};`,
    );
    const parseFnFactory = new Function(
      '_T',
      '_isArr',
      '_isSafeInt',
      '_isFinite',
      '_maxBig',
      '_minBig',
      '_isExactBigFloat',
      '_objProto',
      '_getProto',
      '_isOwnEnum',
      '_closedExtraOk',
      '_initOpenExtras',
      '_res',
      '_sets',
      `return function jitParse(v) {\n${parseLines.join('\n')}\n};`,
    );
    const check = checkFnFactory(
      Array.isArray,
      Number.isSafeInteger,
      Number.isFinite,
      SAFE_MAX_BIG,
      SAFE_MIN_BIG,
      jitIsExactBigFloat,
      JIT_OBJ_PROTO,
      Object.getPrototypeOf,
      isOwnEnum,
      jitCheckClosedExtra,
      checkFast,
      regexes,
      sets,
      subPlans,
    ) as (v: unknown) => boolean;
    const parse = parseFnFactory(
      FAST_TAINT,
      Array.isArray,
      Number.isSafeInteger,
      Number.isFinite,
      SAFE_MAX_BIG,
      SAFE_MIN_BIG,
      jitIsExactBigFloat,
      JIT_OBJ_PROTO,
      Object.getPrototypeOf,
      isOwnEnum,
      jitCheckClosedExtra,
      jitInitOpenExtras,
      regexes,
      sets,
    ) as (v: unknown) => unknown;
    return { check, parse };
  } catch {
    return undefined;
  }
}

function coreRawToPlain(v: unknown): unknown {
  if (v === null || typeof v === 'boolean' || typeof v === 'string' || typeof v === 'number')
    return v;
  if (typeof v === 'bigint') return Number(v);
  if (Array.isArray(v)) return v.map(coreRawToPlain);
  if (v && typeof v === 'object' && (v as any).__jobj) {
    const out: Record<string, unknown> = {};
    for (const [k, x] of (v as any).entries as [string, unknown][]) out[k] = coreRawToPlain(x);
    return out;
  }
  return v;
}

function flattenUnionArms(
  schema: TSchema<any, any, any>,
  schemasByName: Map<string, TSchema<any, any, any>>,
  seen = new Set<TSchema<any, any, any>>(),
): TSchema<any, any, any>[] {
  const s = resolveSchemaTarget(schema, schemasByName);
  if (seen.has(s)) return [];
  seen.add(s);
  if (s.meta.kind === 'union' && s.meta.arms) {
    const out: TSchema<any, any, any>[] = [];
    for (const arm of s.meta.arms) {
      out.push(...flattenUnionArms(arm, schemasByName, seen));
    }
    return out;
  }
  return [s];
}

function litScalarEq(raw: unknown, litVal: unknown): boolean {
  if (raw === litVal) return true;
  if (typeof litVal === 'bigint' && typeof raw === 'number' && Number.isSafeInteger(raw)) {
    return BigInt(raw) === litVal;
  }
  if (typeof raw === 'bigint' && typeof litVal === 'number' && Number.isSafeInteger(litVal)) {
    return BigInt(litVal) === raw;
  }
  return false;
}

function pickUnionObjectArm(
  schema: TSchema<any, any, any>,
  getProp: (name: string) => unknown,
  schemasByName: Map<string, TSchema<any, any, any>>,
): TSchema<any, any, any> | undefined {
  const arms = flattenUnionArms(schema, schemasByName).filter(
    (a) => a.meta.kind === 'object' || a.meta.kind === 'map',
  );
  if (arms.length === 0) return undefined;
  const matched: TSchema<any, any, any>[] = [];
  for (const arm of arms) {
    if (arm.meta.kind !== 'object' || !arm.meta.propSchemas) continue;
    let ok = true;
    let hasDisc = false;
    for (const [pname, ps] of Object.entries(arm.meta.propSchemas)) {
      const target = resolveSchemaTarget(ps, schemasByName);
      if (target.meta.kind !== 'lit') continue;
      hasDisc = true;
      const got = getProp(pname);
      if (got === undefined || !litScalarEq(got, target.meta.litVal)) {
        ok = false;
        break;
      }
    }
    if (ok && hasDisc) matched.push(arm);
  }
  if (matched.length > 0) return matched[0];
  return arms.length === 1 ? arms[0] : undefined;
}

function resolveObjectEffectiveSchema(
  s: TSchema<any, any, any> | undefined,
  getProp: (name: string) => unknown,
  schemasByName: Map<string, TSchema<any, any, any>>,
): TSchema<any, any, any> | undefined {
  if (!s) return undefined;
  if (s.meta.kind === 'union') {
    return pickUnionObjectArm(s, getProp, schemasByName) ?? s;
  }
  return s;
}

function lookupMemberSchema(
  s: TSchema<any, any, any> | undefined,
  key: string,
  schemasByName: Map<string, TSchema<any, any, any>>,
  includeDerived: boolean,
): TSchema<any, any, any> | undefined {
  if (!s) return undefined;
  const direct =
    s.meta.propSchemas?.[key] ??
    (includeDerived ? s.meta.derivedTypes?.[key] : undefined) ??
    s.meta.valSchema;
  if (direct) return direct;
  if (s.meta.kind === 'isect' && s.meta.arms) {
    for (const rawArm of s.meta.arms) {
      const arm = resolveSchemaTarget(rawArm, schemasByName);
      const found = lookupMemberSchema(arm, key, schemasByName, includeDerived);
      if (found) return found;
    }
  }
  return undefined;
}

function pickArrayElemSchema(
  s: TSchema<any, any, any> | undefined,
  schemasByName: Map<string, TSchema<any, any, any>>,
): TSchema<any, any, any> | undefined {
  if (!s) return undefined;
  if (s.meta.elemSchema) return s.meta.elemSchema;
  if (s.meta.kind === 'union') {
    const elems = flattenUnionArms(s, schemasByName)
      .map((a) => a.meta.elemSchema)
      .filter((e): e is TSchema<any, any, any> => e !== undefined);
    if (elems.length === 1) return elems[0];
    if (elems.length > 1) return Type.Union(elems);
  }
  if (s.meta.kind === 'isect' && s.meta.arms) {
    for (const rawArm of s.meta.arms) {
      const arm = resolveSchemaTarget(rawArm, schemasByName);
      if (arm.meta.elemSchema) return arm.meta.elemSchema;
    }
  }
  return undefined;
}

function coreScalarToJs(val: CoreValue): unknown {
  switch (val.k) {
    case 'null':
      return null;
    case 'bool':
    case 'string':
    case 'float':
    case 'int':
      return val.v;
    default:
      return undefined;
  }
}

// Schema-guided conversion from JS host input -> CoreValue
export function jsToCoreValue(
  val: unknown,
  schema: TSchema<any, any, any> | undefined,
  schemasByName: Map<string, TSchema<any, any, any>>,
): CoreValue {
  if (val === null) return { k: 'null' };
  if (typeof val === 'boolean') return { k: 'bool', v: val };
  if (typeof val === 'bigint') return { k: 'int', v: val };
  if (typeof val === 'string') return { k: 'string', v: val };
  if (typeof val === 'number') {
    if (!Number.isFinite(val)) return { k: 'string', v: String(val) }; // triggers E4001 on numeric
    const s = schema ? resolveSchemaTarget(schema, schemasByName) : undefined;
    if (s && isIntBased(s) && !isFloatBased(s)) {
      if (Number.isSafeInteger(val)) return { k: 'int', v: BigInt(val) };
      return { k: 'float', v: Object.is(val, -0) ? 0 : val };
    }
    if (s && isFloatBased(s)) {
      return { k: 'float', v: Object.is(val, -0) ? 0 : val };
    }
    if (s?.meta.kind === 'union' && s.meta.arms) {
      const arms = flattenUnionArms(s, schemasByName);
      const hasIntArm = arms.some((a) => isIntBased(a));
      const hasFloatArm = arms.some((a) => isFloatBased(a));
      if (hasIntArm && !hasFloatArm && Number.isSafeInteger(val)) {
        return { k: 'int', v: BigInt(val) };
      }
      if (hasIntArm && Number.isSafeInteger(val)) return { k: 'int', v: BigInt(val) };
    }
    return { k: 'float', v: Object.is(val, -0) ? 0 : val };
  }
  if (Array.isArray(val)) {
    const s = schema ? resolveSchemaTarget(schema, schemasByName) : undefined;
    const elem = pickArrayElemSchema(s, schemasByName);
    return {
      k: 'array',
      items: val.map((it) => jsToCoreValue(it, elem, schemasByName)),
    };
  }
  if (typeof val === 'object') {
    const obj = val as Record<string, unknown>;
    const resolved = schema ? resolveSchemaTarget(schema, schemasByName) : undefined;
    const s = resolveObjectEffectiveSchema(resolved, (p) => obj[p], schemasByName);
    const entries: [string, CoreValue][] = [];
    for (const [k, v] of Object.entries(obj)) {
      if (v === undefined) continue;
      const memberSchema = lookupMemberSchema(s, k, schemasByName, false);
      entries.push([k, jsToCoreValue(v, memberSchema, schemasByName)]);
    }
    return { k: 'object', entries };
  }
  // Functions / symbols / root undefined -> impossible value so Core fails binding cleanly
  return { k: 'object', entries: [['__invalid_host_value__', { k: 'string', v: typeof val }]] };
}

function resolveSchemaTarget(
  schema: TSchema<any, any, any>,
  schemasByName: Map<string, TSchema<any, any, any>>,
): TSchema<any, any, any> {
  let cur = schema;
  for (let steps = 0; steps < 8; steps++) {
    const next = stepSchemaTarget(cur, schemasByName, true);
    if (!next) return cur;
    cur = next;
  }
  cur = schema;
  const seen = new Set<TSchema<any, any, any>>();
  while (!seen.has(cur)) {
    seen.add(cur);
    const next = stepSchemaTarget(cur, schemasByName, true);
    if (!next) break;
    cur = next;
  }
  return cur;
}

// Convert CoreValue -> JS host value, enforcing JS safe integer boundary for Type.Integer/Uint
export function coreValueToHost(
  val: CoreValue,
  schema: TSchema<any, any, any> | undefined,
  schemasByName: Map<string, TSchema<any, any, any>>,
  segs: Seg[],
  overflowIssues: SchemaIssue[],
): unknown {
  const s = schema ? resolveSchemaTarget(schema, schemasByName) : undefined;
  switch (val.k) {
    case 'null':
      return null;
    case 'bool':
      return val.v;
    case 'string':
      return val.v;
    case 'float':
      return val.v;
    case 'int': {
      const wantsBigInt =
        s?.meta.bigint ||
        (s?.meta.kind === 'union' && flattenUnionArms(s, schemasByName).some((a) => a.meta.bigint));
      if (wantsBigInt) return val.v;
      if (val.v > BigInt(Number.MAX_SAFE_INTEGER) || val.v < BigInt(Number.MIN_SAFE_INTEGER)) {
        const declPath = pathStr(['$', ...segs]);
        overflowIssues.push({
          code: 'E5008',
          severity: 'error',
          message: `integer ${val.v.toString()} exceeds safe JS number range (2^53 - 1); use Type.BigInt()`,
          path: segs.map((sg) => segText(sg)),
          decl_path: declPath,
        });
        return Number(val.v);
      }
      return Number(val.v);
    }
    case 'array': {
      const elem = pickArrayElemSchema(s, schemasByName);
      return val.items.map((it, idx) =>
        coreValueToHost(it, elem, schemasByName, [...segs, idx], overflowIssues),
      );
    }
    case 'object': {
      let eff = s;
      if (s?.meta.kind === 'union') {
        const entryMap = new Map<string, CoreValue>(val.entries);
        eff = resolveObjectEffectiveSchema(
          s,
          (p) => {
            const c = entryMap.get(p);
            return c ? coreScalarToJs(c) : undefined;
          },
          schemasByName,
        );
      }
      const out: Record<string, unknown> = {};
      for (const [k, child] of val.entries) {
        const childSchema = lookupMemberSchema(eff, k, schemasByName, true);
        const childSeg: Seg = eff?.meta.kind === 'map' ? mapKey(k) : k;
        out[k] = coreValueToHost(
          child,
          childSchema,
          schemasByName,
          [...segs, childSeg],
          overflowIssues,
        );
      }
      return out;
    }
  }
}

// ---------------- RelationalFastPlan (refs, referrers, derived, assert/when) ----------------

const REL_FALLBACK: unique symbol = Symbol('decl.relFallback');
const REL_ABSENT: unique symbol = Symbol('decl.relAbsent');
const REL_TAINT: unique symbol = Symbol('decl.relTaint');
const REL_FORCING: unique symbol = Symbol('decl.relForcing');
const REL_UNFORCED_DFLT: unique symbol = Symbol('decl.relUnforcedDflt');
const REL_UNFORCED_DER: unique symbol = Symbol('decl.relUnforcedDer');
const REL_EMPTY_SEGS: Seg[] = [];
const REL_SCRATCH_DIAGS: FastDiag[] = [];
const REL_SCALAR_INST: RelScalarInst = { k: 'scalar' };

type RelRefVal = {
  __relRef: true;
  targetInstId: number;
  str: string;
};

type RelExpr =
  | { k: 'lit'; v: string | number | bigint | boolean | null }
  | { k: 'slot'; idx: number }
  | { k: 'this' }
  | { k: 'parent' }
  | { k: 'root' }
  | { k: 'key' }
  | { k: 'path' }
  | { k: 'member'; x: RelExpr; name: string; safe: boolean }
  | { k: 'tpl'; strs: string[]; exprs: RelExpr[] }
  | { k: 'if'; c: RelExpr; t: RelExpr; f: RelExpr }
  | { k: 'un'; op: '!' | '-'; x: RelExpr }
  | {
      k: 'bin';
      op: '==' | '!=' | '<' | '<=' | '>' | '>=' | '+' | '-' | '*' | '&&' | '||';
      l: RelExpr;
      r: RelExpr;
    }
  | { k: 'refCount'; edgeIdx: number }
  | { k: 'arrCount'; arr: RelExpr };

type RelCompiledDiag =
  | { k: 'none'; name: string }
  | { k: 'tpl'; severity: IrSeverity; strs: string[]; exprs: RelExpr[] };

type RelAssertRule = {
  k: 'assert';
  name: string;
  id: string;
  cond: RelExpr;
  diag: RelCompiledDiag;
};

type RelWhenRule = {
  k: 'when';
  cond: RelExpr;
  asserts: RelAssertRule[];
};

type RelRule = RelAssertRule | RelWhenRule;

type RelSlotDesc = {
  idx: number;
  name: string;
  kind: 'req' | 'opt' | 'dflt' | 'der';
  node: RelNode;
  dfltExpr?: RelExpr;
  derExpr?: RelExpr;
};

type RelOutboundEdge = {
  slotIdx: number;
  edgeIdx: number;
};

type RelRecPlan = {
  recId: number;
  rt: RT;
  name: string | undefined;
  open: boolean;
  closedSuffix: string;
  declaredSet: Set<string>;
  slotByName: Map<string, number>;
  slots: RelSlotDesc[];
  dfltIndices: number[];
  derIndices: number[];
  rules: RelRule[];
  outboundEdges: RelOutboundEdge[];
  hasContainerSlots: boolean;
};

type RelNode =
  | { k: 'leaf'; plan: FastPlan }
  | { k: 'ref'; targetRt: RT; allowedRecIds: Set<number>; tail?: FastTail }
  | { k: 'arr'; elem: RelNode; lo?: number; hi?: number; tail?: FastTail }
  | { k: 'map'; key: FastPlan; val: RelNode; tail?: FastTail }
  | { k: 'rec'; rec: RelRecPlan };

type RelationalFastPlan = {
  root: RelNode;
  recs: RelRecPlan[];
  numEdges: number;
};

type RelContainer = RelRecInst | RelArrInst | RelMapInst | RelScalarInst;

type RelRecInst = {
  k: 'rec';
  instId: number;
  recPlan: RelRecPlan;
  parent: RelContainer | null;
  ownSeg: Seg | null;
  segsCache?: Seg[];
  slots: unknown[];
  slotContainers: (RelContainer | null)[] | null;
  outObj: Record<string, unknown>;
};

type RelArrInst = {
  k: 'arr';
  parent: RelContainer | null;
  ownSeg: Seg | null;
  items: (RelContainer | null)[];
};

type RelMapInst = {
  k: 'map';
  parent: RelContainer | null;
  ownSeg: Seg | null;
  entriesMap: Map<string, RelContainer>;
};

type RelScalarInst = {
  k: 'scalar';
};

type RelPendingRef = {
  inst: RelRecInst;
  slotIdx: number;
  rawStr: string;
  tail: FastTail | undefined;
  allowedRecIds: Set<number>;
  ownSeg: Seg;
  container: RelContainer;
  arr?: (RelRefVal | null)[];
  arrIdx?: number;
  map?: Record<string, RelRefVal>;
  mapKeyStr?: string;
  outArr?: unknown[];
};

function isRelRefVal(v: unknown): v is RelRefVal {
  return typeof v === 'object' && v !== null && (v as RelRefVal).__relRef === true;
}

function isRelRecInst(v: unknown): v is RelRecInst {
  return typeof v === 'object' && v !== null && (v as RelRecInst).k === 'rec';
}

function buildRelSegs(node: RelContainer | null): Seg[] {
  if (!node || node.k === 'scalar') return [];
  if (node.k === 'rec' && node.segsCache) return node.segsCache;
  const rev: Seg[] = [];
  let cur: RelContainer | null = node;
  while (cur && cur.k !== 'scalar') {
    if (cur.ownSeg !== null) rev.push(cur.ownSeg);
    cur = cur.parent;
  }
  rev.reverse();
  if (node.k === 'rec') node.segsCache = rev;
  return rev;
}

function copyRelSegs(node: RelContainer | null, extra?: Seg | null): Seg[] {
  const base = buildRelSegs(node).slice();
  if (extra !== undefined && extra !== null) base.push(extra);
  return base;
}

function compileRelTemplate(
  parts: TemplateParts,
  compileSub: (e: AstExpr) => RelExpr | undefined,
): { strs: string[]; exprs: RelExpr[] } | undefined {
  const strs: string[] = [];
  const exprs: RelExpr[] = [];
  let acc = '';
  for (const p of parts) {
    if (typeof p === 'string') {
      acc += p;
    } else {
      const ce = compileSub(p);
      if (!ce) return undefined;
      strs.push(acc);
      acc = '';
      exprs.push(ce);
    }
  }
  strs.push(acc);
  return { strs, exprs };
}

function compileRelExpr(
  e: AstExpr,
  rec: RelRecPlan,
  allowReferrers: boolean,
  edgeIndexMap: Map<string, { typeName: string; member: string; idx: number }>,
  locals: Map<string, RelExpr>,
): RelExpr | undefined {
  const go = (x: AstExpr): RelExpr | undefined =>
    compileRelExpr(x, rec, allowReferrers, edgeIndexMap, locals);

  switch (e.e) {
    case 'lit': {
      const v = e.v;
      if (
        v === null ||
        typeof v === 'boolean' ||
        typeof v === 'string' ||
        typeof v === 'number' ||
        typeof v === 'bigint'
      ) {
        return { k: 'lit', v };
      }
      return undefined;
    }
    case 'name': {
      const loc = locals.get(e.name);
      if (loc) return loc;
      const idx = rec.slotByName.get(e.name);
      if (idx !== undefined) return { k: 'slot', idx };
      return undefined;
    }
    case 'ctx': {
      if (e.name === '$this') return { k: 'this' };
      if (e.name === '$parent') return { k: 'parent' };
      if (e.name === '$root') return { k: 'root' };
      if (e.name === '$key') return { k: 'key' };
      if (e.name === '$path') return { k: 'path' };
      return undefined;
    }
    case 'paren':
      return go(e.x);
    case 'template': {
      const tpl = compileRelTemplate(e.parts, go);
      return tpl ? { k: 'tpl', ...tpl } : undefined;
    }
    case 'if': {
      const c = go(e.c);
      const t = go(e.t);
      const f = go(e.f);
      return c && t && f ? { k: 'if', c, t, f } : undefined;
    }
    case 'un': {
      if (e.op !== '!' && e.op !== '-') return undefined;
      const x = go(e.x);
      return x ? { k: 'un', op: e.op, x } : undefined;
    }
    case 'bin': {
      if (e.op === '|>') {
        const call: AstExpr =
          e.r.e === 'call'
            ? { e: 'call', fn: e.r.fn, args: [e.l, ...e.r.args] }
            : { e: 'call', fn: e.r, args: [e.l] };
        return go(call);
      }
      if (
        e.op !== '==' &&
        e.op !== '!=' &&
        e.op !== '<' &&
        e.op !== '<=' &&
        e.op !== '>' &&
        e.op !== '>=' &&
        e.op !== '+' &&
        e.op !== '-' &&
        e.op !== '*' &&
        e.op !== '&&' &&
        e.op !== '||'
      ) {
        return undefined;
      }
      const l = go(e.l);
      const r = go(e.r);
      return l && r ? { k: 'bin', op: e.op, l, r } : undefined;
    }
    case 'member': {
      const x = go(e.x);
      return x ? { k: 'member', x, name: e.name, safe: Boolean(e.safe) } : undefined;
    }
    case 'call': {
      if (
        e.fn.e === 'member' &&
        e.fn.name === 'count' &&
        e.fn.x.e === 'member' &&
        e.fn.x.name === 'array' &&
        e.fn.x.x.e === 'name' &&
        e.fn.x.x.name === 'std' &&
        e.args.length === 1
      ) {
        const arg0 = e.args[0];
        if (arg0.e === 'referrers') {
          if (!allowReferrers) return undefined;
          const ek = `${arg0.type}|${arg0.member}`;
          let entry = edgeIndexMap.get(ek);
          if (!entry) {
            entry = { typeName: arg0.type, member: arg0.member, idx: edgeIndexMap.size };
            edgeIndexMap.set(ek, entry);
          }
          return { k: 'refCount', edgeIdx: entry.idx };
        }
        const arr = go(arg0);
        return arr ? { k: 'arrCount', arr } : undefined;
      }
      return undefined;
    }
    default:
      return undefined;
  }
}

function relContainsRef(node: RelNode): boolean {
  if (node.k === 'ref') return true;
  if (node.k === 'arr') return relContainsRef(node.elem);
  if (node.k === 'map') return relContainsRef(node.val);
  return false;
}

function compileRelationalFastPlan(
  model: CompiledModel,
  rootSchema: TSchema<any, any, any>,
  schemasByName: Map<string, TSchema<any, any, any>>,
): RelationalFastPlan | undefined {
  if (model.linkedModules.length !== 1) return undefined;
  const env = model.linkedEntry.env;
  if (env.roots.size > 0 || env.consts.size > 0 || env.funcs.size > 0 || env.inputs.size !== 1) {
    return undefined;
  }
  const inputDecl = env.inputs.get('__value');
  if (!inputDecl) return undefined;
  const rootRt = env.resolve(inputDecl.type);

  const leafMemo = new Map<RT, Map<TSchema<any, any, any> | undefined, FastRecPlan>>();
  const recMemo = new Map<RT, Map<TSchema<any, any, any> | undefined, RelRecPlan>>();
  const recs: RelRecPlan[] = [];
  const refNodes: Extract<RelNode, { k: 'ref' }>[] = [];
  const edgeIndexMap = new Map<string, { typeName: string; member: string; idx: number }>();
  const emptyLocals = new Map<string, RelExpr>();

  const compileNode = (rt: RT, schema: TSchema<any, any, any> | undefined): RelNode | undefined => {
    const s = unwrapFastSchema(schema, schemasByName);
    const tail = extractFastTail(rt);
    switch (rt.t) {
      case 'prim':
      case 'lit':
      case 'range':
      case 'pattern': {
        const fp = compileFastPlan(rt, s, schemasByName, leafMemo);
        if (fp.t === 'other') return undefined;
        return { k: 'leaf', plan: fp };
      }
      case 'ref': {
        if (rt.target?.t !== 'rec') return undefined;
        const rn: Extract<RelNode, { k: 'ref' }> = {
          k: 'ref',
          targetRt: rt.target,
          allowedRecIds: new Set<number>(),
          tail,
        };
        refNodes.push(rn);
        return rn;
      }
      case 'arr': {
        const elemSchema = s?.meta.elemSchema;
        const elem = compileNode(rt.elem, elemSchema);
        if (!elem) return undefined;
        return { k: 'arr', elem, lo: rt.lo, hi: rt.hi, tail };
      }
      case 'map': {
        if (rt.key.t !== 'prim' && rt.key.t !== 'lit' && rt.key.t !== 'pattern') {
          return undefined;
        }
        const keyPlan = compileFastPlan(rt.key, undefined, schemasByName, leafMemo);
        if (keyPlan.t === 'other') return undefined;
        const valSchema = s?.meta.valSchema;
        const val = compileNode(rt.val, valSchema);
        if (!val) return undefined;
        return { k: 'map', key: keyPlan, val, tail };
      }
      case 'rec': {
        if (rt.ctxDecls && rt.ctxDecls.length > 0) return undefined;
        let bySchema = recMemo.get(rt);
        if (!bySchema) {
          bySchema = new Map();
          recMemo.set(rt, bySchema);
        }
        const hit = bySchema.get(s);
        if (hit) return { k: 'rec', rec: hit };

        const recName: string | undefined = rt.name;
        const slots: RelSlotDesc[] = [];
        const slotByName = new Map<string, number>();
        const declaredSet = new Set<string>();
        const dfltIndices: number[] = [];
        const derIndices: number[] = [];
        const rec: RelRecPlan = {
          recId: recs.length,
          rt,
          name: recName,
          open: Boolean(rt.open),
          closedSuffix: recName ? ` ${recName}` : '',
          declaredSet,
          slotByName,
          slots,
          dfltIndices,
          derIndices,
          rules: [],
          outboundEdges: [],
          hasContainerSlots: false,
        };
        recs.push(rec);
        bySchema.set(s, rec);

        for (let i = 0; i < rt.members.length; i++) {
          const m = rt.members[i];
          if (m.hidden || isUnsafeProtoKey(m.name)) return undefined;
          if (m.conj && m.conj.length > 1) return undefined;
          if (m.kind !== 'req' && m.kind !== 'opt' && m.kind !== 'dflt' && m.kind !== 'der') {
            return undefined;
          }
          if (m.kind === 'dflt' && m.type?.t === 'ref') return undefined;
          if (
            m.kind === 'der' &&
            (!m.type ||
              m.type.t === 'ref' ||
              m.type.t === 'rec' ||
              m.type.t === 'arr' ||
              m.type.t === 'map')
          ) {
            return undefined;
          }
          const memSchema = s?.meta.propSchemas?.[m.name];
          const memNode = compileNode(m.type, memSchema);
          if (!memNode) return undefined;
          if (memNode.k === 'rec' || memNode.k === 'arr' || memNode.k === 'map') {
            rec.hasContainerSlots = true;
          }
          const idx = slots.length;
          declaredSet.add(m.name);
          slotByName.set(m.name, idx);
          slots.push({ idx, name: m.name, kind: m.kind, node: memNode });
          if (m.kind === 'dflt') dfltIndices.push(idx);
          if (m.kind === 'der') derIndices.push(idx);
        }

        // Second pass over members so expressions can forward-reference later slots on the same record
        for (let i = 0; i < rt.members.length; i++) {
          const m = rt.members[i];
          if (m.kind === 'dflt') {
            const ce = compileRelExpr(m.dflt, rec, false, edgeIndexMap, emptyLocals);
            if (!ce) return undefined;
            slots[i].dfltExpr = ce;
          } else if (m.kind === 'der') {
            const ce = compileRelExpr(m.expr, rec, false, edgeIndexMap, emptyLocals);
            if (!ce) return undefined;
            slots[i].derExpr = ce;
          }
        }

        const compileAssert = (
          aName: string,
          aCond: AstExpr,
          aTail: any,
          origin: string | undefined,
          menv: any,
        ): RelAssertRule | undefined => {
          const prefix = origin ?? recName;
          if (!prefix) return undefined;
          const cond = compileRelExpr(aCond, rec, true, edgeIndexMap, emptyLocals);
          if (!cond) return undefined;
          let diag: RelCompiledDiag;
          if (!aTail) {
            diag = { k: 'none', name: aName };
          } else if (aTail.t === 'inline') {
            const sev = aTail.severity as IrSeverity;
            const tpl = compileRelTemplate(aTail.template, (ex) =>
              compileRelExpr(ex, rec, true, edgeIndexMap, emptyLocals),
            );
            if (!tpl) return undefined;
            diag = { k: 'tpl', severity: sev, ...tpl };
          } else if (aTail.t === 'ref') {
            const def = (menv ?? env).diags.get(aTail.name);
            if (!def || def.params.length !== aTail.args.length) return undefined;
            const paramLocals = new Map<string, RelExpr>();
            for (let pi = 0; pi < def.params.length; pi++) {
              const argEx = compileRelExpr(aTail.args[pi], rec, true, edgeIndexMap, emptyLocals);
              if (!argEx) return undefined;
              paramLocals.set(def.params[pi].name, argEx);
            }
            const tpl = compileRelTemplate(def.template, (ex) =>
              compileRelExpr(ex, rec, true, edgeIndexMap, paramLocals),
            );
            if (!tpl) return undefined;
            diag = { k: 'tpl', severity: def.severity as IrSeverity, ...tpl };
          } else {
            return undefined;
          }
          return { k: 'assert', name: aName, id: `${prefix}.${aName}`, cond, diag };
        };

        for (const a of rt.asserts ?? []) {
          if (a.kind === 'assert') {
            const r = compileAssert(a.name, a.cond, a.tail, a.origin, a.menv);
            if (!r) return undefined;
            rec.rules.push(r);
          } else if (a.kind === 'when') {
            const cond = compileRelExpr(a.cond, rec, true, edgeIndexMap, emptyLocals);
            if (!cond) return undefined;
            const asserts: RelAssertRule[] = [];
            for (const b of a.body as MemberAst[]) {
              if (b.m !== 'assert') return undefined;
              const r = compileAssert(b.name, b.cond, b.tail, a.origin, a.menv);
              if (!r) return undefined;
              asserts.push(r);
            }
            rec.rules.push({ k: 'when', cond, asserts });
          } else {
            return undefined;
          }
        }

        return { k: 'rec', rec };
      }
      default:
        return undefined;
    }
  };

  const root = compileNode(rootRt, rootSchema);
  if (!root || root.k === 'ref') return undefined;

  for (const rn of refNodes) {
    for (const rec of recs) {
      if (subsumes(env, rec.rt, rn.targetRt)) {
        rn.allowedRecIds.add(rec.recId);
      }
    }
  }

  for (const edge of edgeIndexMap.values()) {
    for (const rec of recs) {
      if (rec.name !== edge.typeName) continue;
      const sIdx = rec.slotByName.get(edge.member);
      if (sIdx === undefined) continue;
      const sNode = rec.slots[sIdx].node;
      if (sNode.k === 'ref') {
        rec.outboundEdges.push({ slotIdx: sIdx, edgeIdx: edge.idx });
      } else if (relContainsRef(sNode)) {
        return undefined;
      }
    }
  }

  return { root, recs, numEdges: edgeIndexMap.size };
}

function relSafeBigToNum(b: bigint): number | undefined {
  if (b < SAFE_MIN_BIG || b > SAFE_MAX_BIG) return undefined;
  return Number(b);
}

function relEq(a: unknown, b: unknown): boolean | typeof REL_FALLBACK {
  if (isRelRefVal(a) || isRelRefVal(b)) {
    const idA = isRelRefVal(a) ? a.targetInstId : isRelRecInst(a) ? a.instId : -1;
    const idB = isRelRefVal(b) ? b.targetInstId : isRelRecInst(b) ? b.instId : -1;
    if (idA < 0 || idB < 0) return REL_FALLBACK;
    return idA === idB;
  }
  if (typeof a === typeof b) return a === b;
  if (typeof a === 'number' && typeof b === 'bigint') {
    return Number.isSafeInteger(a) && BigInt(a) === b;
  }
  if (typeof a === 'bigint' && typeof b === 'number') {
    return Number.isSafeInteger(b) && a === BigInt(b);
  }
  return false;
}

function relCmp(a: unknown, b: unknown): number | typeof REL_FALLBACK {
  if (typeof a === 'number' && typeof b === 'number') {
    return a < b ? -1 : a > b ? 1 : 0;
  }
  if (typeof a === 'bigint' && typeof b === 'bigint') {
    return a < b ? -1 : a > b ? 1 : 0;
  }
  if (typeof a === 'number' && typeof b === 'bigint') {
    if (!Number.isSafeInteger(a)) return REL_FALLBACK;
    const ba = BigInt(a);
    return ba < b ? -1 : ba > b ? 1 : 0;
  }
  if (typeof a === 'bigint' && typeof b === 'number') {
    if (!Number.isSafeInteger(b)) return REL_FALLBACK;
    const bb = BigInt(b);
    return a < bb ? -1 : a > bb ? 1 : 0;
  }
  if (typeof a === 'string' && typeof b === 'string') {
    return a < b ? -1 : a > b ? 1 : 0;
  }
  return REL_FALLBACK;
}

function relToStr(v: unknown): string | typeof REL_FALLBACK {
  if (typeof v === 'string') return v;
  if (typeof v === 'bigint') return v.toString();
  if (typeof v === 'number') return String(v);
  if (typeof v === 'boolean') return String(v);
  return REL_FALLBACK;
}

function resolveRelCanonicalPath(
  rawStr: string,
  rootInst: RelContainer,
): { k: 'found'; node: RelContainer } | { k: 'dangling' } | { k: 'fallback' } {
  const len = rawStr.length;
  if (len === 0) return { k: 'fallback' };
  let pos = 1;
  if (rawStr.charCodeAt(0) !== 36) {
    // Non-$ identifier root cannot match '__value' -> check identifier syntax then dangling
    const c0 = rawStr.charCodeAt(0);
    if (!((c0 >= 65 && c0 <= 90) || (c0 >= 97 && c0 <= 122) || c0 === 95)) {
      return { k: 'fallback' };
    }
    while (pos < len) {
      const ch = rawStr.charCodeAt(pos);
      if (
        (ch >= 65 && ch <= 90) ||
        (ch >= 97 && ch <= 122) ||
        (ch >= 48 && ch <= 57) ||
        ch === 95
      ) {
        pos++;
      } else {
        break;
      }
    }
    while (pos < len) {
      const ch = rawStr.charCodeAt(pos);
      if (ch === 46) {
        pos++;
        if (pos >= len) return { k: 'fallback' };
        const s0 = rawStr.charCodeAt(pos);
        if (!((s0 >= 65 && s0 <= 90) || (s0 >= 97 && s0 <= 122) || s0 === 95)) {
          return { k: 'fallback' };
        }
        pos++;
        while (pos < len) {
          const sc = rawStr.charCodeAt(pos);
          if (
            (sc >= 65 && sc <= 90) ||
            (sc >= 97 && sc <= 122) ||
            (sc >= 48 && sc <= 57) ||
            sc === 95
          ) {
            pos++;
          } else {
            break;
          }
        }
      } else if (ch === 91) {
        const close = rawStr.indexOf(']', pos + 1);
        if (close < 0) return { k: 'fallback' };
        if (rawStr.charCodeAt(pos + 1) === 34) {
          if (close <= pos + 2 || rawStr.charCodeAt(close - 1) !== 34) return { k: 'fallback' };
          for (let q = pos + 2; q < close - 1; q++) {
            const qc = rawStr.charCodeAt(q);
            if (qc === 34 || qc === 92 || qc < 32) return { k: 'fallback' };
          }
        } else {
          if (close === pos + 1) return { k: 'fallback' };
          for (let q = pos + 1; q < close; q++) {
            const qc = rawStr.charCodeAt(q);
            if (qc < 48 || qc > 57) return { k: 'fallback' };
          }
        }
        pos = close + 1;
      } else {
        return { k: 'fallback' };
      }
    }
    return { k: 'dangling' };
  }

  let cur: RelContainer = rootInst;
  let dangling = false;
  while (pos < len) {
    const ch = rawStr.charCodeAt(pos);
    if (ch === 46) {
      pos++;
      if (pos >= len) return { k: 'fallback' };
      const s0 = rawStr.charCodeAt(pos);
      if (!((s0 >= 65 && s0 <= 90) || (s0 >= 97 && s0 <= 122) || s0 === 95)) {
        return { k: 'fallback' };
      }
      const start = pos;
      pos++;
      while (pos < len) {
        const sc = rawStr.charCodeAt(pos);
        if (
          (sc >= 65 && sc <= 90) ||
          (sc >= 97 && sc <= 122) ||
          (sc >= 48 && sc <= 57) ||
          sc === 95
        ) {
          pos++;
        } else {
          break;
        }
      }
      if (dangling) continue;
      const name = rawStr.slice(start, pos);
      if (cur.k !== 'rec' || name === 'true' || name === 'false' || name === 'null') {
        dangling = true;
        continue;
      }
      const sIdx = cur.recPlan.slotByName.get(name);
      if (sIdx === undefined) {
        dangling = true;
        continue;
      }
      const sNode = cur.recPlan.slots[sIdx].node;
      if (sNode.k === 'ref') return { k: 'fallback' };
      const sv = cur.slots[sIdx];
      if (sv === REL_UNFORCED_DER || sv === REL_UNFORCED_DFLT) return { k: 'fallback' };
      if (sv === REL_ABSENT || sv === REL_TAINT) {
        dangling = true;
        continue;
      }
      if (sNode.k === 'leaf') {
        cur = REL_SCALAR_INST;
      } else {
        const sub = cur.slotContainers ? cur.slotContainers[sIdx] : null;
        if (!sub) {
          dangling = true;
          continue;
        }
        cur = sub;
      }
    } else if (ch === 91) {
      const close = rawStr.indexOf(']', pos + 1);
      if (close < 0) return { k: 'fallback' };
      if (rawStr.charCodeAt(pos + 1) === 34) {
        if (close <= pos + 2 || rawStr.charCodeAt(close - 1) !== 34) return { k: 'fallback' };
        for (let q = pos + 2; q < close - 1; q++) {
          const qc = rawStr.charCodeAt(q);
          if (qc === 34 || qc === 92 || qc < 32) return { k: 'fallback' };
        }
        const key = rawStr.slice(pos + 2, close - 1);
        pos = close + 1;
        if (dangling) continue;
        if (cur.k === 'map') {
          const hit = cur.entriesMap.get(key);
          if (!hit) {
            dangling = true;
            continue;
          }
          cur = hit;
        } else if (cur.k === 'rec') {
          if (dotSpellable(key)) {
            dangling = true;
            continue;
          }
          const sIdx = cur.recPlan.slotByName.get(key);
          if (sIdx === undefined) {
            dangling = true;
            continue;
          }
          const sNode = cur.recPlan.slots[sIdx].node;
          if (sNode.k === 'ref') return { k: 'fallback' };
          const sv = cur.slots[sIdx];
          if (sv === REL_UNFORCED_DER || sv === REL_UNFORCED_DFLT) return { k: 'fallback' };
          if (sv === REL_ABSENT || sv === REL_TAINT) {
            dangling = true;
            continue;
          }
          if (sNode.k === 'leaf') {
            cur = REL_SCALAR_INST;
          } else {
            const sub = cur.slotContainers ? cur.slotContainers[sIdx] : null;
            if (!sub) {
              dangling = true;
              continue;
            }
            cur = sub;
          }
        } else {
          dangling = true;
        }
      } else {
        if (close === pos + 1) return { k: 'fallback' };
        let idx = 0;
        for (let q = pos + 1; q < close; q++) {
          const qc = rawStr.charCodeAt(q);
          if (qc < 48 || qc > 57) return { k: 'fallback' };
          idx = idx * 10 + (qc - 48);
        }
        pos = close + 1;
        if (dangling) continue;
        if (cur.k !== 'arr') {
          dangling = true;
          continue;
        }
        const item = cur.items[idx];
        if (!item) {
          dangling = true;
          continue;
        }
        cur = item;
      }
    } else {
      return { k: 'fallback' };
    }
  }
  return dangling ? { k: 'dangling' } : { k: 'found', node: cur };
}

function runRelationalFastPlan(
  rawRoot: unknown,
  plan: RelationalFastPlan,
  fromJson: boolean,
):
  | { ok: true; value: unknown; warnings: SchemaIssue[]; issues: SchemaIssue[] }
  | { ok: false; issues: SchemaIssue[]; warnings: SchemaIssue[] }
  | typeof REL_FALLBACK {
  const diags: FastDiag[] = [];
  const instances: RelRecInst[] = [];
  const pendingRefs: RelPendingRef[] = [];
  let fallbackNeeded = false;

  const bindNode = (
    raw: unknown,
    node: RelNode,
    parent: RelContainer | null,
    ownSeg: Seg | null,
  ): { val: unknown; container: RelContainer | null } => {
    if (fallbackNeeded) return { val: REL_TAINT, container: null };
    switch (node.k) {
      case 'leaf': {
        REL_SCRATCH_DIAGS.length = 0;
        const out = validateFastPlan(raw, node.plan, REL_EMPTY_SEGS, REL_SCRATCH_DIAGS, fromJson);
        if (out === FAST_TAINT || REL_SCRATCH_DIAGS.length > 0) {
          REL_SCRATCH_DIAGS.length = 0;
          validateFastPlan(raw, node.plan, copyRelSegs(parent, ownSeg), diags, fromJson);
          return { val: REL_TAINT, container: null };
        }
        return { val: out, container: REL_SCALAR_INST };
      }
      case 'ref': {
        if (typeof raw !== 'string') {
          fastFail(
            node.tail,
            copyRelSegs(parent, ownSeg),
            'expected reference path',
            'E4001',
            diags,
          );
          return { val: REL_TAINT, container: null };
        }
        return { val: raw, container: null };
      }
      case 'arr': {
        if (!Array.isArray(raw)) {
          fastFail(node.tail, copyRelSegs(parent, ownSeg), 'expected array', 'E4001', diags);
          return { val: REL_TAINT, container: null };
        }
        if (
          node.lo !== undefined &&
          (raw.length < node.lo || (node.hi !== undefined && raw.length > node.hi))
        ) {
          fastFail(
            node.tail,
            copyRelSegs(parent, ownSeg),
            `array size ${raw.length} outside ${node.lo}..${node.hi}`,
            'E4001',
            diags,
          );
          return { val: REL_TAINT, container: null };
        }
        const len = raw.length;
        const arrInst: RelArrInst = {
          k: 'arr',
          parent,
          ownSeg,
          items: new Array(len),
        };
        const outArr: unknown[] = new Array(len);
        let outLen = 0;
        for (let i = 0; i < len; i++) {
          const r = bindNode(raw[i], node.elem, arrInst, i);
          if (fallbackNeeded) return { val: REL_TAINT, container: null };
          arrInst.items[i] = r.container;
          if (r.val !== REL_TAINT) {
            if (node.elem.k === 'ref') {
              const outIdx = outLen++;
              outArr[outIdx] = r.val;
              pendingRefs.push({
                inst: null as any,
                slotIdx: -1,
                rawStr: r.val as string,
                tail: node.elem.tail,
                allowedRecIds: node.elem.allowedRecIds,
                ownSeg: i,
                container: arrInst,
                outArr,
                arrIdx: outIdx,
              });
            } else {
              outArr[outLen++] = r.val;
            }
          }
        }
        if (outLen !== len) outArr.length = outLen;
        return { val: outArr, container: arrInst };
      }
      case 'map': {
        if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
          fastFail(node.tail, copyRelSegs(parent, ownSeg), 'expected map', 'E4001', diags);
          return { val: REL_TAINT, container: null };
        }
        const entriesMap = new Map<string, RelContainer>();
        const mapInst: RelMapInst = {
          k: 'map',
          parent,
          ownSeg,
          entriesMap,
        };
        const outObj: Record<string, unknown> = {};
        const step = (k: string, v: unknown) => {
          if (isUnsafeProtoKey(k)) {
            fallbackNeeded = true;
            return;
          }
          if (!(node.key.t === 'prim' && node.key.name === 'string')) {
            REL_SCRATCH_DIAGS.length = 0;
            const kCheck = validateFastPlan(k, node.key, REL_EMPTY_SEGS, REL_SCRATCH_DIAGS, false);
            if (kCheck === FAST_TAINT || REL_SCRATCH_DIAGS.length > 0) {
              REL_SCRATCH_DIAGS.length = 0;
              validateFastPlan(k, node.key, copyRelSegs(mapInst), diags, false);
              return;
            }
          }
          const mk = mapKey(k);
          const r = bindNode(v, node.val, mapInst, mk);
          if (fallbackNeeded) return;
          if (r.val !== REL_TAINT) {
            if (r.container) entriesMap.set(k, r.container);
            outObj[k] = r.val;
            if (node.val.k === 'ref') {
              pendingRefs.push({
                inst: null as any,
                slotIdx: -1,
                rawStr: r.val as string,
                tail: node.val.tail,
                allowedRecIds: node.val.allowedRecIds,
                ownSeg: mk,
                container: mapInst,
                map: outObj as Record<string, RelRefVal>,
                mapKeyStr: k,
              });
            }
          }
        };
        if (fromJson && (raw as any).__jobj) {
          const es = (raw as any).entries as [string, unknown][];
          for (let i = 0; i < es.length; i++) {
            step(es[i][0], es[i][1]);
            if (fallbackNeeded) return { val: REL_TAINT, container: null };
          }
        } else {
          const obj = raw as Record<string, unknown>;
          for (const k in obj) {
            if (!Object.prototype.hasOwnProperty.call(obj, k)) continue;
            const v = obj[k];
            if (v === undefined) continue;
            step(k, v);
            if (fallbackNeeded) return { val: REL_TAINT, container: null };
          }
        }
        return { val: outObj, container: mapInst };
      }
      case 'rec': {
        if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
          diags.push({
            severity: 'error',
            message: 'expected record',
            segs: copyRelSegs(parent, ownSeg),
            code: 'E4001',
          });
          return { val: REL_TAINT, container: null };
        }
        const rec = node.rec;
        const slotCount = rec.slots.length;
        const slots = new Array<unknown>(slotCount);
        for (let i = 0; i < slotCount; i++) {
          const sd = rec.slots[i];
          slots[i] =
            sd.kind === 'dflt'
              ? REL_UNFORCED_DFLT
              : sd.kind === 'der'
                ? REL_UNFORCED_DER
                : REL_ABSENT;
        }
        const slotContainers = rec.hasContainerSlots
          ? new Array<RelContainer | null>(slotCount).fill(null)
          : null;
        const outObj: Record<string, unknown> = {};
        const inst: RelRecInst = {
          k: 'rec',
          instId: instances.length,
          recPlan: rec,
          parent,
          ownSeg,
          slots,
          slotContainers,
          outObj,
        };
        instances.push(inst);

        const processKey = (k: string, rawV: unknown) => {
          if (isUnsafeProtoKey(k)) {
            fallbackNeeded = true;
            return;
          }
          const sIdx = rec.slotByName.get(k);
          if (sIdx === undefined) {
            if (rec.open) {
              outObj[k] = fromJson ? coreRawToPlain(rawV) : rawV;
            } else {
              diags.push({
                severity: 'error',
                message: `undeclared member ${k} on closed record${rec.closedSuffix}`,
                segs: copyRelSegs(inst, k),
                code: 'E4003',
              });
            }
            return;
          }
          const sd = rec.slots[sIdx];
          if (sd.kind === 'der') {
            fallbackNeeded = true;
            return;
          }
          if (sd.node.k === 'leaf') {
            const lp = sd.node.plan;
            if (!fromJson) {
              if (lp.t === 'prim') {
                if (lp.name === 'string' && typeof rawV === 'string') {
                  slots[sIdx] = rawV;
                  outObj[k] = rawV;
                  return;
                }
                if (lp.name === 'bool' && typeof rawV === 'boolean') {
                  slots[sIdx] = rawV;
                  outObj[k] = rawV;
                  return;
                }
                if (lp.name === 'float' && typeof rawV === 'number' && Number.isFinite(rawV)) {
                  const nv = rawV === 0 ? 0 : rawV;
                  slots[sIdx] = nv;
                  outObj[k] = nv;
                  return;
                }
              } else if (
                lp.t === 'range' &&
                lp.base === 'int' &&
                !lp.wantsBigInt &&
                !lp.excl &&
                typeof rawV === 'number' &&
                Number.isSafeInteger(rawV) &&
                lp.loSafeNum !== undefined &&
                lp.hiSafeNum !== undefined &&
                rawV >= lp.loSafeNum &&
                rawV <= lp.hiSafeNum
              ) {
                slots[sIdx] = rawV;
                outObj[k] = rawV;
                return;
              }
            }
            REL_SCRATCH_DIAGS.length = 0;
            const out = validateFastPlan(rawV, lp, REL_EMPTY_SEGS, REL_SCRATCH_DIAGS, fromJson);
            if (out === FAST_TAINT || REL_SCRATCH_DIAGS.length > 0) {
              REL_SCRATCH_DIAGS.length = 0;
              validateFastPlan(rawV, lp, copyRelSegs(inst, k), diags, fromJson);
              slots[sIdx] = REL_TAINT;
              return;
            }
            slots[sIdx] = out;
            outObj[k] = out;
            return;
          }
          if (sd.node.k === 'ref') {
            if (typeof rawV !== 'string') {
              fastFail(
                sd.node.tail,
                copyRelSegs(inst, k),
                'expected reference path',
                'E4001',
                diags,
              );
              slots[sIdx] = REL_TAINT;
              return;
            }
            slots[sIdx] = REL_UNFORCED_DER; // marked before Pass 2 ref resolution
            pendingRefs.push({
              inst,
              slotIdx: sIdx,
              rawStr: rawV,
              tail: sd.node.tail,
              allowedRecIds: sd.node.allowedRecIds,
              ownSeg: k,
              container: inst,
            });
            outObj[k] = rawV;
            return;
          }
          const r = bindNode(rawV, sd.node, inst, k);
          if (fallbackNeeded) return;
          slots[sIdx] = r.val;
          if (slotContainers) slotContainers[sIdx] = r.container;
          if (r.val !== REL_TAINT) {
            outObj[k] = r.val;
          }
        };

        if (fromJson && (raw as any).__jobj) {
          const es = (raw as any).entries as [string, unknown][];
          const seenKeys = new Set<string>();
          for (let i = 0; i < es.length; i++) {
            const k = es[i][0];
            if (seenKeys.has(k)) {
              fallbackNeeded = true;
              return { val: REL_TAINT, container: null };
            }
            seenKeys.add(k);
          }
          for (let i = 0; i < es.length; i++) {
            processKey(es[i][0], es[i][1]);
            if (fallbackNeeded) return { val: REL_TAINT, container: null };
          }
        } else {
          const obj = raw as Record<string, unknown>;
          for (const k in obj) {
            if (!Object.prototype.hasOwnProperty.call(obj, k)) continue;
            const v = obj[k];
            if (v === undefined) continue;
            processKey(k, v);
            if (fallbackNeeded) return { val: REL_TAINT, container: null };
          }
        }

        // Check missing required members (E4002)
        for (let i = 0; i < slotCount; i++) {
          const sd = rec.slots[i];
          if (sd.kind === 'req' && slots[i] === REL_ABSENT) {
            slots[i] = REL_TAINT;
            diags.push({
              severity: 'error',
              message: `required member ${sd.name} missing`,
              segs: copyRelSegs(inst, sd.name),
              code: 'E4002',
            });
          }
        }
        return { val: outObj, container: inst };
      }
    }
  };

  const rootRes = bindNode(rawRoot, plan.root, null, null);
  if (fallbackNeeded) return REL_FALLBACK;
  const rootContainer = rootRes.container;

  // Pass 2a: Resolve all ref<Target> paths
  if (rootContainer) {
    let anyRecHasBehavior: boolean | undefined;
    const hasRecBehavior = (): boolean => {
      if (anyRecHasBehavior === undefined) {
        anyRecHasBehavior = plan.recs.some(
          (r) => r.rules.length > 0 || r.derIndices.length > 0 || r.dfltIndices.length > 0,
        );
      }
      return anyRecHasBehavior;
    };
    for (let i = 0; i < pendingRefs.length; i++) {
      const pr = pendingRefs[i];
      const targetRes = resolveRelCanonicalPath(pr.rawStr, rootContainer);
      if (targetRes.k === 'fallback') return REL_FALLBACK;
      if (targetRes.k === 'dangling') {
        if (pr.slotIdx < 0 && hasRecBehavior()) return REL_FALLBACK;
        diags.push({
          severity: 'error',
          message: `dangling reference ${pr.rawStr}`,
          segs: copyRelSegs(pr.container, pr.ownSeg),
          code: 'E6002',
        });
        if (pr.slotIdx >= 0) pr.inst.slots[pr.slotIdx] = REL_TAINT;
        continue;
      }
      const targetNode = targetRes.node;
      if (targetNode.k !== 'rec' || !pr.allowedRecIds.has(targetNode.recPlan.recId)) {
        if (pr.slotIdx < 0 && hasRecBehavior()) return REL_FALLBACK;
        fastFail(
          pr.tail,
          copyRelSegs(pr.container, pr.ownSeg),
          `reference target ${pr.rawStr} does not satisfy expected type`,
          'E4001',
          diags,
        );
        if (pr.slotIdx >= 0) pr.inst.slots[pr.slotIdx] = REL_TAINT;
        continue;
      }
      const refVal: RelRefVal = {
        __relRef: true,
        targetInstId: targetNode.instId,
        str: pr.rawStr,
      };
      if (pr.slotIdx >= 0) {
        pr.inst.slots[pr.slotIdx] = refVal;
        pr.inst.outObj[pr.inst.recPlan.slots[pr.slotIdx].name] = pr.rawStr;
      } else if (pr.outArr && pr.arrIdx !== undefined) {
        pr.outArr[pr.arrIdx] = pr.rawStr;
        if (pr.arr) pr.arr[pr.arrIdx] = refVal;
      } else if (pr.map && pr.mapKeyStr !== undefined) {
        pr.map[pr.mapKeyStr] = pr.rawStr as any;
      }
    }
  }

  let edgeCounts: Int32Array | null = null;
  const numInst = instances.length;

  const evalRelExpr = (ex: RelExpr, inst: RelRecInst): unknown => {
    if (fallbackNeeded) return REL_TAINT;
    switch (ex.k) {
      case 'lit':
        return ex.v;
      case 'this':
        return inst;
      case 'parent':
        return inst.parent && inst.parent.k === 'rec'
          ? inst.parent
          : ((fallbackNeeded = true), REL_TAINT);
      case 'root':
        return rootContainer && rootContainer.k === 'rec'
          ? rootContainer
          : ((fallbackNeeded = true), REL_TAINT);
      case 'key': {
        const pSegs = buildRelSegs(inst);
        const parSegs =
          inst.parent && inst.parent.k !== 'scalar' ? buildRelSegs(inst.parent) : null;
        if (!inst.parent || !parSegs || pSegs.length < parSegs.length + 2) {
          fallbackNeeded = true;
          return REL_TAINT;
        }
        const seg = pSegs[pSegs.length - 1];
        const st = segText(seg);
        return typeof st === 'number' ? BigInt(st) : st;
      }
      case 'path': {
        const pSegs = buildRelSegs(inst);
        return pSegs.length === 0 ? '$' : pathStr(['$', ...pSegs]);
      }
      case 'slot':
        return forceSlot(inst, ex.idx);
      case 'member': {
        const xv = evalRelExpr(ex.x, inst);
        if (xv === REL_TAINT || fallbackNeeded) return REL_TAINT;
        if (ex.safe && (xv === null || xv === REL_ABSENT)) return REL_ABSENT;
        let target: RelRecInst | undefined;
        if (isRelRefVal(xv)) {
          target = instances[xv.targetInstId];
        } else if (isRelRecInst(xv)) {
          target = xv;
        } else {
          fallbackNeeded = true;
          return REL_TAINT;
        }
        const sIdx = target.recPlan.slotByName.get(ex.name);
        if (sIdx === undefined) {
          if (target.recPlan.open && ex.name in target.outObj) {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          return REL_ABSENT;
        }
        return forceSlot(target, sIdx);
      }
      case 'tpl': {
        let out = ex.strs[0];
        for (let i = 0; i < ex.exprs.length; i++) {
          const vv = evalRelExpr(ex.exprs[i], inst);
          if (vv === REL_TAINT || fallbackNeeded) return REL_TAINT;
          const s = relToStr(vv);
          if (s === REL_FALLBACK) {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          out += s + ex.strs[i + 1];
        }
        return out;
      }
      case 'if': {
        const cv = evalRelExpr(ex.c, inst);
        if (cv === REL_TAINT || fallbackNeeded) return REL_TAINT;
        if (typeof cv !== 'boolean') {
          fallbackNeeded = true;
          return REL_TAINT;
        }
        return evalRelExpr(cv ? ex.t : ex.f, inst);
      }
      case 'un': {
        const xv = evalRelExpr(ex.x, inst);
        if (xv === REL_TAINT || fallbackNeeded) return REL_TAINT;
        if (ex.op === '!') {
          if (typeof xv !== 'boolean') {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          return !xv;
        }
        if (typeof xv === 'bigint') return -xv;
        if (typeof xv === 'number') return -xv === 0 ? 0 : -xv;
        fallbackNeeded = true;
        return REL_TAINT;
      }
      case 'bin': {
        if (ex.op === '&&' || ex.op === '||') {
          const lv = evalRelExpr(ex.l, inst);
          if (lv === REL_TAINT || fallbackNeeded) return REL_TAINT;
          if (typeof lv !== 'boolean') {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          if (ex.op === '&&' && !lv) return false;
          if (ex.op === '||' && lv) return true;
          const rv = evalRelExpr(ex.r, inst);
          if (rv === REL_TAINT || fallbackNeeded) return REL_TAINT;
          if (typeof rv !== 'boolean') {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          return rv;
        }
        const lv = evalRelExpr(ex.l, inst);
        if (lv === REL_TAINT || fallbackNeeded) return REL_TAINT;
        const rv = evalRelExpr(ex.r, inst);
        if (rv === REL_TAINT || fallbackNeeded) return REL_TAINT;
        if (ex.op === '==' || ex.op === '!=') {
          const eq = relEq(lv, rv);
          if (eq === REL_FALLBACK) {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          return ex.op === '==' ? eq : !eq;
        }
        if (ex.op === '<' || ex.op === '<=' || ex.op === '>' || ex.op === '>=') {
          const c = relCmp(lv, rv);
          if (c === REL_FALLBACK) {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          if (ex.op === '<') return c < 0;
          if (ex.op === '<=') return c <= 0;
          if (ex.op === '>') return c > 0;
          return c >= 0;
        }
        // '+' | '-' | '*'
        if (typeof lv === 'number' && typeof rv === 'number') {
          const ans = ex.op === '+' ? lv + rv : ex.op === '-' ? lv - rv : lv * rv;
          if (!Number.isFinite(ans)) {
            fallbackNeeded = true;
            return REL_TAINT;
          }
          return Object.is(ans, -0) ? 0 : ans;
        }
        if (typeof lv === 'bigint' && typeof rv === 'bigint') {
          return ex.op === '+' ? lv + rv : ex.op === '-' ? lv - rv : lv * rv;
        }
        if (
          (typeof lv === 'number' && typeof rv === 'bigint') ||
          (typeof lv === 'bigint' && typeof rv === 'number')
        ) {
          const nl =
            typeof lv === 'bigint'
              ? relSafeBigToNum(lv)
              : Number.isSafeInteger(lv)
                ? lv
                : undefined;
          const nr =
            typeof rv === 'bigint'
              ? relSafeBigToNum(rv)
              : Number.isSafeInteger(rv)
                ? rv
                : undefined;
          if (nl !== undefined && nr !== undefined) {
            const ans = ex.op === '+' ? nl + nr : ex.op === '-' ? nl - nr : nl * nr;
            if (Number.isSafeInteger(ans)) return ans;
          }
        }
        fallbackNeeded = true;
        return REL_TAINT;
      }
      case 'refCount':
        return edgeCounts ? edgeCounts[ex.edgeIdx * numInst + inst.instId] : 0;
      case 'arrCount': {
        const av = evalRelExpr(ex.arr, inst);
        if (av === REL_TAINT || fallbackNeeded) return REL_TAINT;
        if (!Array.isArray(av)) {
          fallbackNeeded = true;
          return REL_TAINT;
        }
        return av.length;
      }
    }
  };

  const forceSlot = (inst: RelRecInst, idx: number): unknown => {
    const cur = inst.slots[idx];
    if (cur === REL_FORCING) {
      fallbackNeeded = true;
      return REL_TAINT;
    }
    if (cur !== REL_UNFORCED_DFLT && cur !== REL_UNFORCED_DER) return cur;
    const sd = inst.recPlan.slots[idx];
    const ex = cur === REL_UNFORCED_DFLT ? sd.dfltExpr! : sd.derExpr!;
    inst.slots[idx] = REL_FORCING;
    const rawVal = evalRelExpr(ex, inst);
    if (rawVal === REL_TAINT || fallbackNeeded) {
      inst.slots[idx] = REL_TAINT;
      return REL_TAINT;
    }
    const coercedVal =
      typeof rawVal === 'bigint' &&
      sd.node.k === 'leaf' &&
      ((sd.node.plan.t === 'prim' && sd.node.plan.name === 'int' && !sd.node.plan.wantsBigInt) ||
        (sd.node.plan.t === 'range' && sd.node.plan.base === 'int' && !sd.node.plan.wantsBigInt))
        ? (relSafeBigToNum(rawVal) ?? ((fallbackNeeded = true), rawVal))
        : rawVal;
    if (fallbackNeeded) {
      inst.slots[idx] = REL_TAINT;
      return REL_TAINT;
    }
    // Check leaf constraint identically (e.g., E5008 / range / pattern / string)
    const leafCheck = sd.node;
    if (leafCheck.k === 'leaf') {
      REL_SCRATCH_DIAGS.length = 0;
      const out = validateFastPlan(
        coercedVal,
        leafCheck.plan,
        REL_EMPTY_SEGS,
        REL_SCRATCH_DIAGS,
        false,
      );
      if (out === FAST_TAINT || REL_SCRATCH_DIAGS.length > 0) {
        REL_SCRATCH_DIAGS.length = 0;
        validateFastPlan(coercedVal, leafCheck.plan, copyRelSegs(inst, sd.name), diags, false);
        inst.slots[idx] = REL_TAINT;
        return REL_TAINT;
      }
      inst.slots[idx] = out;
      inst.outObj[sd.name] = out;
      return out;
    }
    fallbackNeeded = true;
    inst.slots[idx] = REL_TAINT;
    return REL_TAINT;
  };

  // Pass 2b: Force omitted defaults first, then derived slots (preserves Engine.serialize member order)
  for (let i = 0; i < numInst; i++) {
    const inst = instances[i];
    const dflts = inst.recPlan.dfltIndices;
    for (let j = 0; j < dflts.length; j++) {
      if (inst.slots[dflts[j]] === REL_UNFORCED_DFLT) {
        forceSlot(inst, dflts[j]);
        if (fallbackNeeded) return REL_FALLBACK;
      }
    }
  }
  for (let i = 0; i < numInst; i++) {
    const inst = instances[i];
    const ders = inst.recPlan.derIndices;
    for (let j = 0; j < ders.length; j++) {
      if (inst.slots[ders[j]] === REL_UNFORCED_DER) {
        forceSlot(inst, ders[j]);
        if (fallbackNeeded) return REL_FALLBACK;
      }
    }
  }

  // Pass 2c: Count ctx.referrers inbound edges once per referrer edge
  if (plan.numEdges > 0 && numInst > 0) {
    edgeCounts = new Int32Array(plan.numEdges * numInst);
    for (let i = 0; i < numInst; i++) {
      const inst = instances[i];
      const edges = inst.recPlan.outboundEdges;
      for (let j = 0; j < edges.length; j++) {
        const edge = edges[j];
        const val = inst.slots[edge.slotIdx];
        if (isRelRefVal(val)) {
          edgeCounts[edge.edgeIdx * numInst + val.targetInstId] += 1;
        }
      }
    }
  }

  // Pass 3: Evaluate Assert and When rules
  const runAssert = (inst: RelRecInst, rule: RelAssertRule) => {
    const cv = evalRelExpr(rule.cond, inst);
    if (cv === REL_TAINT || fallbackNeeded) return;
    if (typeof cv !== 'boolean') {
      fallbackNeeded = true;
      return;
    }
    if (cv) return;
    if (rule.diag.k === 'none') {
      diags.push({
        severity: 'error',
        id: rule.id,
        message: `assert ${rule.name} failed`,
        segs: buildRelSegs(inst).slice(),
        code: 'E6001',
      });
      return;
    }
    const { severity, strs, exprs } = rule.diag;
    let msg = strs[0];
    for (let i = 0; i < exprs.length; i++) {
      const vv = evalRelExpr(exprs[i], inst);
      if (vv === REL_TAINT || fallbackNeeded) {
        fallbackNeeded = true;
        return;
      }
      const s = relToStr(vv);
      if (s === REL_FALLBACK) {
        fallbackNeeded = true;
        return;
      }
      msg += s + strs[i + 1];
    }
    const code = severity === 'error' ? 'E6001' : severity === 'warn' ? 'W6001' : 'I6001';
    diags.push({
      severity,
      id: rule.id,
      message: msg,
      segs: buildRelSegs(inst).slice(),
      code,
    });
  };

  for (let i = 0; i < numInst; i++) {
    const inst = instances[i];
    const rules = inst.recPlan.rules;
    for (let j = 0; j < rules.length; j++) {
      const r = rules[j];
      if (r.k === 'assert') {
        runAssert(inst, r);
        if (fallbackNeeded) return REL_FALLBACK;
      } else {
        const cv = evalRelExpr(r.cond, inst);
        if (cv === REL_TAINT) continue;
        if (fallbackNeeded) return REL_FALLBACK;
        if (typeof cv !== 'boolean') return REL_FALLBACK;
        if (cv) {
          for (let k = 0; k < r.asserts.length; k++) {
            runAssert(inst, r.asserts[k]);
            if (fallbackNeeded) return REL_FALLBACK;
          }
        }
      }
    }
  }

  if (diags.length > 1) diags.sort(cmpFastDiags);
  const issues: SchemaIssue[] = new Array(diags.length);
  let hasError = false;
  let warnCount = 0;
  for (let i = 0; i < diags.length; i++) {
    const issue = fastDiagToSchemaIssue(diags[i]);
    issues[i] = issue;
    if (issue.severity === 'error') hasError = true;
    else warnCount++;
  }
  const warnings =
    warnCount === 0
      ? []
      : warnCount === issues.length
        ? issues
        : issues.filter((i) => i.severity !== 'error');

  if (hasError || rootRes.val === REL_TAINT) {
    return { ok: false, issues, warnings };
  }
  return { ok: true, value: rootRes.val, warnings, issues };
}

// ---------------- TypeCompiler & CompiledSchema ----------------

export type ParseOptions = {
  engineMode?: 'auto' | 'core';
};

export type SafeParseResult<Out> =
  | {
      ok: true;
      value: Out;
      warnings: SchemaIssue[];
      issues: SchemaIssue[];
    }
  | {
      ok: false;
      issues: SchemaIssue[];
      warnings: SchemaIssue[];
    };

export class CompiledSchema<In = unknown, Out = In> implements StandardSchemaV1<In, Out> {
  private readonly compiledModel: CompiledModel;
  private readonly envelope: IrEnvelope;
  private readonly rootSchema: TSchema<In, Out, any>;
  private readonly schemasByName: Map<string, TSchema<any, any, any>>;
  private readonly anonRootName: string | undefined;
  private readonly defaultEngineMode: 'auto' | 'core';
  readonly isPureStructural: boolean;
  private readonly fastPlan: FastPlan | undefined;
  private readonly jitCheck: ((v: unknown) => boolean) | undefined;
  private readonly jitParse: ((v: unknown) => unknown) | undefined;
  private readonly relPlan: RelationalFastPlan | undefined;
  private readonly stdOpts: StandardOptions;

  constructor(
    compiledModel: CompiledModel,
    envelope: IrEnvelope,
    rootSchema: TSchema<In, Out, any>,
    schemasByName: Map<string, TSchema<any, any, any>>,
    anonRootName: string | undefined,
    defaultEngineMode: 'auto' | 'core',
    pureStructural: boolean,
    fastPlan: FastPlan | undefined,
    jitPlan:
      { check: (v: unknown) => boolean; parse: (v: unknown) => unknown } | undefined = undefined,
    relPlan: RelationalFastPlan | undefined = undefined,
    stdOpts: StandardOptions = {},
  ) {
    this.compiledModel = compiledModel;
    this.envelope = envelope;
    this.rootSchema = rootSchema;
    this.schemasByName = schemasByName;
    this.anonRootName = anonRootName;
    this.defaultEngineMode = defaultEngineMode;
    this.isPureStructural = pureStructural;
    this.fastPlan = fastPlan;
    this.jitCheck = jitPlan?.check;
    this.jitParse = jitPlan?.parse;
    this.relPlan = relPlan;
    this.stdOpts = stdOpts;
  }

  /** Underlying `decl-ir/v1` envelope. */
  toIr(): IrEnvelope {
    return this.envelope;
  }

  /** Underlying warm `CompiledModel`. */
  model(): CompiledModel {
    return this.compiledModel;
  }

  private runFast(raw: unknown, fromJson: boolean): SafeParseResult<Out> {
    const fastDiags: FastDiag[] = [];
    const segs: Seg[] = [];
    const outVal = validateFastPlan(raw, this.fastPlan!, segs, fastDiags, fromJson);
    if (outVal === FAST_TAINT || fastDiags.length > 0) {
      if (fastDiags.length > 1) fastDiags.sort(cmpFastDiags);
      const issues: SchemaIssue[] = new Array(fastDiags.length);
      for (let i = 0; i < fastDiags.length; i++) {
        issues[i] = fastDiagToSchemaIssue(fastDiags[i]);
      }
      return {
        ok: false,
        issues,
        warnings:
          issues.length === 1 && issues[0].severity === 'error'
            ? []
            : issues.filter((i) => i.severity !== 'error'),
      };
    }
    return {
      ok: true,
      value: outVal as Out,
      warnings: [],
      issues: [],
    };
  }

  private runCore(input: CoreInput): SafeParseResult<Out> {
    const res = this.compiledModel.evaluateValueOnly({
      inputs: { __value: input },
      outputs: ['__value'],
    });
    const issues = res.diagnostics.map((d) => coreDiagToSchemaIssue(d, '__value'));
    const warnings = issues.filter((i) => i.severity !== 'error');
    if (!res.ok) {
      return { ok: false, issues, warnings };
    }
    const coreOut = res.outputsValue.__value;
    const overflowIssues: SchemaIssue[] = [];
    const hostVal = coreValueToHost(
      coreOut,
      this.rootSchema,
      this.schemasByName,
      [],
      overflowIssues,
    );
    if (overflowIssues.length > 0) {
      const all = [...issues, ...overflowIssues];
      return { ok: false, issues: all, warnings };
    }
    return { ok: true, value: hostVal as Out, warnings, issues };
  }

  safeParse(input: unknown, options?: ParseOptions): SafeParseResult<Out> {
    const mode = options?.engineMode ?? this.defaultEngineMode;
    if (mode === 'auto' && this.isPureStructural && this.fastPlan) {
      if (input === undefined || typeof input === 'function' || typeof input === 'symbol') {
        const coreInput: CoreInput = {
          kind: 'value',
          value: jsToCoreValue(input, this.rootSchema, this.schemasByName),
        };
        return this.runCore(coreInput);
      }
      if (this.jitParse) {
        const jitOut = this.jitParse(input);
        if (jitOut !== FAST_TAINT) {
          return { ok: true, value: jitOut as Out, warnings: [], issues: [] };
        }
      }
      return this.runFast(input, false);
    }
    if (
      mode === 'auto' &&
      this.relPlan &&
      input !== undefined &&
      typeof input !== 'function' &&
      typeof input !== 'symbol'
    ) {
      const relRes = runRelationalFastPlan(input, this.relPlan, false);
      if (relRes !== REL_FALLBACK) return relRes as SafeParseResult<Out>;
    }
    const coreInput: CoreInput = {
      kind: 'value',
      value: jsToCoreValue(input, this.rootSchema, this.schemasByName),
    };
    return this.runCore(coreInput);
  }

  parse(input: unknown, options?: ParseOptions): Out {
    const r = this.safeParse(input, options);
    if (!r.ok) throw new SchemaError(r.issues);
    return r.value;
  }

  safeParseJson(jsonText: string, options?: ParseOptions): SafeParseResult<Out> {
    const mode = options?.engineMode ?? this.defaultEngineMode;
    if (mode === 'auto' && ((this.isPureStructural && this.fastPlan) || this.relPlan)) {
      let parsed: unknown;
      try {
        JSON.parse(jsonText);
        parsed = readJson(jsonText);
      } catch {
        const issue: SchemaIssue = {
          code: 'E6004',
          severity: 'error',
          message: 'bound document is not well-formed JSON',
          path: [],
          decl_path: '$',
        };
        return { ok: false, issues: [issue], warnings: [] };
      }
      if (this.isPureStructural && this.fastPlan) {
        return this.runFast(parsed, true);
      }
      if (this.relPlan) {
        const relRes = runRelationalFastPlan(parsed, this.relPlan, true);
        if (relRes !== REL_FALLBACK) return relRes as SafeParseResult<Out>;
      }
    }
    return this.runCore({ kind: 'json', text: jsonText });
  }

  parseJson(jsonText: string, options?: ParseOptions): Out {
    const r = this.safeParseJson(jsonText, options);
    if (!r.ok) throw new SchemaError(r.issues);
    return r.value;
  }

  validate(input: unknown, options?: ParseOptions): SchemaIssue[] {
    return this.safeParse(input, options).issues;
  }

  check(input: unknown, options?: ParseOptions): input is Out {
    const mode = options?.engineMode ?? this.defaultEngineMode;
    if (mode === 'auto' && this.isPureStructural && this.fastPlan) {
      if (input === undefined || typeof input === 'function' || typeof input === 'symbol') {
        const r = this.runCore({
          kind: 'value',
          value: jsToCoreValue(input, this.rootSchema, this.schemasByName),
        });
        return r.ok && !(this.stdOpts.failOnWarn && r.warnings.length > 0);
      }
      return this.jitCheck ? this.jitCheck(input) : checkFast(input, this.fastPlan, false);
    }
    const r = this.safeParse(input, options);
    return r.ok && !(this.stdOpts.failOnWarn && r.warnings.length > 0);
  }

  assert(input: unknown, options?: ParseOptions): void {
    const mode = options?.engineMode ?? this.defaultEngineMode;
    if (
      mode === 'auto' &&
      this.isPureStructural &&
      this.fastPlan &&
      input !== undefined &&
      typeof input !== 'function' &&
      typeof input !== 'symbol' &&
      (this.jitCheck ? this.jitCheck(input) : checkFast(input, this.fastPlan, false))
    ) {
      return;
    }
    const r = this.safeParse(input, options);
    if (!r.ok || (this.stdOpts.failOnWarn && r.warnings.length > 0)) {
      throw new SchemaError(r.issues);
    }
  }

  private stripSpec(): StripRootSpec {
    return {
      inputName: '__value',
      ...(this.anonRootName ? { typeName: this.anonRootName } : {}),
    };
  }

  dependencies(): StaticDependencyGraph {
    return this.compiledModel.dependencies({ stripRoot: this.stripSpec() });
  }

  depsOf(id: string, options?: DependencyQueryOptions): string[] {
    return this.compiledModel.depsOf(id, { ...options, stripRoot: this.stripSpec() });
  }

  dependentsOf(id: string, options?: DependencyQueryOptions): string[] {
    return this.compiledModel.dependentsOf(id, { ...options, stripRoot: this.stripSpec() });
  }

  traceDependencies(input: unknown): RuntimeDependencyTrace<Out> {
    return this.traceDependenciesInput({
      kind: 'value',
      value: jsToCoreValue(input, this.rootSchema, this.schemasByName),
    });
  }

  traceDependenciesJson(jsonText: string): RuntimeDependencyTrace<Out> {
    return this.traceDependenciesInput({ kind: 'json', text: jsonText });
  }

  private traceDependenciesInput(coreInput: CoreInput): RuntimeDependencyTrace<Out> {
    const rawTrace = this.compiledModel.traceDependencies(
      { __value: coreInput },
      { stripRoot: '__value', outputs: ['__value'] },
    );
    const outTrace: RuntimeDependencyTrace<Out> = {
      ok: rawTrace.ok,
      issues: rawTrace.issues,
      instances: rawTrace.instances,
      instancesByType: rawTrace.instancesByType,
      refs: rawTrace.refs,
      outboundRefs: rawTrace.outboundRefs,
      inboundRefs: rawTrace.inboundRefs,
      constraints: rawTrace.constraints,
      forward: rawTrace.forward,
      reverse: rawTrace.reverse,
      forwardTransitive: rawTrace.forwardTransitive,
      reverseTransitive: rawTrace.reverseTransitive,
    };
    if (rawTrace.ok && rawTrace.outputsValue?.__value) {
      const overflowIssues: SchemaIssue[] = [];
      const val = coreValueToHost(
        rawTrace.outputsValue.__value,
        this.rootSchema,
        this.schemasByName,
        [],
        overflowIssues,
      );
      if (overflowIssues.length > 0) {
        outTrace.ok = false;
        outTrace.issues = [...rawTrace.issues, ...overflowIssues];
      } else {
        outTrace.value = val as Out;
      }
    }
    return outTrace;
  }

  withStandardOptions(options: StandardOptions): CompiledSchema<In, Out> {
    return new CompiledSchema(
      this.compiledModel,
      this.envelope,
      this.rootSchema,
      this.schemasByName,
      this.anonRootName,
      this.defaultEngineMode,
      this.isPureStructural,
      this.fastPlan,
      this.jitCheck && this.jitParse ? { check: this.jitCheck, parse: this.jitParse } : undefined,
      this.relPlan,
      { ...this.stdOpts, ...options },
    );
  }

  get '~standard'(): StandardSchemaV1<In, Out>['~standard'] {
    return {
      version: 1,
      vendor: 'decl-lang',
      validate: (value: unknown) => {
        const res = this.safeParse(value);
        if (res.warnings.length > 0 && this.stdOpts.onWarnings) {
          this.stdOpts.onWarnings(res.warnings);
        }
        const failIssues = this.stdOpts.failOnWarn
          ? res.issues
          : res.issues.filter((i) => i.severity === 'error');
        if (!res.ok || failIssues.length > 0) {
          return {
            issues: failIssues.map((i) => ({
              message: i.message,
              ...(i.path.length > 0 ? { path: i.path } : {}),
            })),
          };
        }
        return { value: res.value };
      },
    };
  }
}

export function buildSchemaIrEnvelope(
  schemaOrSpec: TSchema<any, any, any> | SchemaCompileInput,
  options?: SchemaCompileOptions,
): {
  envelope: IrEnvelope;
  rootSchema: TSchema<any, any, any>;
  schemasByName: Map<string, TSchema<any, any, any>>;
  anonRootName: string | undefined;
} {
  const isSpec = !(SchemaKind in schemaOrSpec);
  const spec: SchemaCompileInput = isSpec ? schemaOrSpec : { root: schemaOrSpec };
  const modId = spec.moduleId ?? options?.moduleId ?? '<schema>';

  const namedSchemas = new Map<TSchema<any, any, any>, string>();
  const schemasByName = new Map<string, TSchema<any, any, any>>();
  const diagsMap = new Map<string, DiagnosticDef<any>>();
  const autoCount = { n: 0 };

  for (const d of spec.diagnostics ?? []) diagsMap.set(d.diagName, d);
  for (const [name, s] of Object.entries(spec.types ?? {})) {
    schemasByName.set(name, s);
    namedSchemas.set(s, name);
  }
  for (const s of schemasByName.values()) {
    findSchemaNamed(s, namedSchemas, diagsMap, schemasByName, autoCount);
  }
  findSchemaNamed(spec.root, namedSchemas, diagsMap, schemasByName, autoCount);

  const decls: IrDecl[] = [];

  for (const dim of spec.dimensions ?? []) {
    decls.push({
      d: 'dimension',
      name: dim.name,
      ...(dim.terms ? { terms: dim.terms } : {}),
      ...(dim.exported !== undefined ? { exported: dim.exported } : { exported: true }),
    });
  }
  for (const unit of spec.units ?? []) {
    decls.push({
      d: 'unit',
      name: unit.name,
      ...(unit.dim !== undefined ? { dim: unit.dim } : {}),
      ...(unit.factor !== undefined ? { factor: toIrExpr(unit.factor) } : {}),
      ...(unit.base !== undefined ? { base: unit.base } : {}),
      ...(unit.exported !== undefined ? { exported: unit.exported } : { exported: true }),
    });
  }
  for (const [name, c] of Object.entries(spec.consts ?? {})) {
    decls.push({
      d: 'const',
      name,
      ...(c.type ? { type: resolveIrRefs(c.type, namedSchemas, false) } : {}),
      expr: toIrExpr(c.expr),
      ...(c.exported !== undefined ? { exported: c.exported } : { exported: true }),
    });
  }
  for (const d of diagsMap.values()) {
    decls.push({
      d: 'diagnostic',
      name: d.diagName,
      params: d.params.map((p: { name: string; type: TSchema<any, any, any> }) => ({
        name: p.name,
        type: resolveIrRefs(p.type, namedSchemas, false),
      })),
      severity: d.severity,
      template: d.template,
      exported: true,
    });
  }
  for (const [name, s] of schemasByName) {
    decls.push({
      d: 'type',
      name,
      type: resolveIrRefs(s, namedSchemas, true),
      ...(s.annotations ? { annotations: s.annotations } : {}),
      exported: true,
    });
  }

  let rootTypeName = namedSchemas.get(spec.root);
  let anonRootName: string | undefined;
  if (!rootTypeName) {
    rootTypeName = '__Root';
    anonRootName = '__Root';
    decls.push({
      d: 'type',
      name: rootTypeName,
      type: resolveIrRefs(spec.root, namedSchemas, true),
      ...(spec.root.annotations ? { annotations: spec.root.annotations } : {}),
      exported: true,
    });
  }
  decls.push({
    d: 'input',
    name: '__value',
    type: { k: 'named', name: rootTypeName, args: [] },
    exported: true,
  });

  const envelope: IrEnvelope = {
    ir_version: IR_VERSION,
    entry: modId,
    modules: [{ id: modId, declarations: decls }],
    extensions: [],
  };
  return { envelope, rootSchema: spec.root, schemasByName, anonRootName };
}

export const TypeCompiler = {
  compile<In = unknown, Out = In>(
    schemaOrSpec: TSchema<In, Out, any> | SchemaCompileInput<TSchema<In, Out, any>>,
    options?: SchemaCompileOptions,
  ): CompiledSchema<In, Out> {
    const isSpec = !(SchemaKind in schemaOrSpec);
    const engineMode =
      options?.engineMode ??
      (isSpec ? (schemaOrSpec as SchemaCompileInput).engineMode : undefined) ??
      'auto';
    const { envelope, rootSchema, schemasByName, anonRootName } = buildSchemaIrEnvelope(
      schemaOrSpec,
      options,
    );
    const res = compileModel(envelope);
    if (!res.ok || !res.model) {
      const issues: SchemaIssue[] = res.diagnostics.map((d: CoreDiagnostic) =>
        coreDiagToSchemaIssue(d, '__value'),
      );
      throw new SchemaError(issues, `schema compilation failed: ${issues[0]?.message ?? 'error'}`);
    }
    const pure = isPureStructuralEnvelope(envelope);
    const inputDecl = res.model.linkedEntry.env.inputs.get('__value');
    const fastPlan =
      pure && inputDecl
        ? compileFastPlan(
            res.model.linkedEntry.env.resolve(inputDecl.type),
            rootSchema,
            schemasByName,
            new Map(),
          )
        : undefined;
    const jitPlan = fastPlan ? compileFastJit(fastPlan) : undefined;
    const relPlan = !pure
      ? compileRelationalFastPlan(res.model, rootSchema, schemasByName)
      : undefined;
    return new CompiledSchema<In, Out>(
      res.model,
      envelope,
      rootSchema as TSchema<In, Out, any>,
      schemasByName,
      anonRootName,
      engineMode,
      pure,
      fastPlan,
      jitPlan,
      relPlan,
    );
  },

  validateIr(envelope: IrEnvelope): CoreDiagnostic[] {
    return validateIrEnvelope(envelope);
  },
};
