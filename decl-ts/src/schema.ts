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
  normalizePathSegments,
  normalizeTracePath,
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
  leafRecs,
  mapKey,
  parsePath,
  pathStr,
  readJson,
  segText,
  sortDiags,
  type Diag,
  type RT,
  type Seg,
} from './semantics.ts';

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
      items: val.map((item) => ({ spread: false, expr: liftLiteralToIr(item) })),
    };
  }
  if (typeof val === 'object') {
    return {
      e: 'obj',
      entries: Object.entries(val as Record<string, unknown>)
        .filter(([, v]) => v !== undefined)
        .map(([key, v]) => ({ kind: 'kv' as const, key, val: liftLiteralToIr(v) })),
    };
  }
  throw new Error(`cannot lift value of type ${typeof val} into IrExpr`);
}

function toIrExpr(val: unknown, floatHint?: boolean): IrExpr {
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
}

function collectRefsFromEntries(entries: Record<string, ExprLike<any>>): TSchema<any, any, any>[] {
  const out: TSchema<any, any, any>[] = [];
  for (const v of Object.values(entries)) {
    if (v instanceof SchemaExpr) out.push(...v.refs);
  }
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
  return schema.ir.k === 'prim' && schema.ir.name === 'float';
}

function isIntBased(schema: TSchema<any, any, any>): boolean {
  if (schema.meta.bigint || schema.meta.intBounded || schema.meta.uintFlag) return true;
  if (schema.meta.innerSchema) return isIntBased(schema.meta.innerSchema);
  return (
    (schema.ir.k === 'prim' && (schema.ir.name === 'int' || schema.ir.name === 'uint')) ||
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

function unwrapOptionalDefault(s: TSchema<any, any, any>): TSchema<any, any, any> {
  let cur = s;
  while (cur.meta.optional || cur.meta.hasDefault) {
    if (!cur.meta.innerSchema) break;
    cur = cur.meta.innerSchema;
  }
  return cur;
}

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

// Fast structural runtime engine over resolved `RT` preserving 100% parity with `Engine.bind`
type FastDiag = {
  severity: IrSeverity;
  id?: string;
  message: string;
  segs: Seg[];
  code: string;
};

function fastFail(rt: RT, segs: Seg[], msg: string, code = 'E4001', diags: FastDiag[] = []): never {
  const tail = rt?.tail;
  if (tail && tail.t === 'inline') {
    diags.push({
      severity: 'error',
      id: rt.name,
      message: tail.template.filter((p: any) => typeof p === 'string').join(''),
      segs,
      code: 'E4001',
    });
  } else {
    diags.push({ severity: 'error', message: msg, segs, code });
  }
  throw new FastTaint();
}

class FastTaint extends Error {
  readonly isTaint = true;
}

function fastKindMatches(raw: unknown, rt: RT): boolean {
  switch (rt.t) {
    case 'prim':
      if (rt.name === 'int')
        return typeof raw === 'bigint' || (typeof raw === 'number' && Number.isSafeInteger(raw));
      if (rt.name === 'float') return typeof raw === 'number' && Number.isFinite(raw);
      if (rt.name === 'bool') return typeof raw === 'boolean';
      if (rt.name === 'string') return typeof raw === 'string';
      if (rt.name === 'null') return raw === null;
      return false;
    case 'lit':
      if (typeof rt.v === 'bigint') {
        return (
          raw === rt.v ||
          (typeof raw === 'number' && Number.isSafeInteger(raw) && BigInt(raw) === rt.v)
        );
      }
      return raw === rt.v;
    case 'range':
      return rt.base === 'int'
        ? typeof raw === 'bigint' || (typeof raw === 'number' && Number.isSafeInteger(raw))
        : typeof raw === 'number' && Number.isFinite(raw);
    case 'pattern':
      return typeof raw === 'string';
    case 'arr':
      return Array.isArray(raw);
    case 'rec':
    case 'map':
      return (
        (raw !== null && typeof raw === 'object' && !Array.isArray(raw)) ||
        (raw !== null && typeof raw === 'object' && (raw as any).__jobj)
      );
    default:
      return true;
  }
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

function safeJsInt(
  bv: bigint,
  schema: TSchema<any, any, any> | undefined,
  segs: Seg[],
  diags: FastDiag[],
): number | bigint {
  if (
    !schema?.meta.bigint &&
    (bv > BigInt(Number.MAX_SAFE_INTEGER) || bv < BigInt(Number.MIN_SAFE_INTEGER))
  ) {
    diags.push({
      severity: 'error',
      message: `integer ${bv.toString()} exceeds safe JS number range (2^53 - 1); use Type.BigInt()`,
      segs,
      code: 'E5008',
    });
    throw new FastTaint();
  }
  return schema?.meta.bigint ? bv : Number(bv);
}

function validateFast(
  raw: unknown,
  rt: RT,
  schema: TSchema<any, any, any> | undefined,
  segs: Seg[],
  diags: FastDiag[],
  fromJson: boolean,
): unknown {
  switch (rt.t) {
    case 'prim': {
      if (rt.name === 'int') {
        if (typeof raw === 'bigint') return safeJsInt(raw, schema, segs, diags);
        if (!fromJson && typeof raw === 'number' && Number.isSafeInteger(raw)) {
          return schema?.meta.bigint ? BigInt(raw) : raw;
        }
        return fastFail(rt, segs, 'expected int', 'E4001', diags);
      }
      if (rt.name === 'float') {
        if (typeof raw === 'number' && Number.isFinite(raw)) return Object.is(raw, -0) ? 0 : raw;
        if (
          typeof raw === 'bigint' &&
          BigInt(Number(raw)) === raw &&
          Number.isFinite(Number(raw))
        ) {
          return Number(raw);
        }
        return fastFail(rt, segs, 'expected float', 'E4001', diags);
      }
      if (rt.name === 'bool' && typeof raw === 'boolean') return raw;
      if (rt.name === 'string' && typeof raw === 'string') return raw;
      if (rt.name === 'null' && raw === null) return raw;
      return fastFail(rt, segs, `expected ${rt.name}`, 'E4001', diags);
    }
    case 'lit': {
      if (typeof rt.v === 'bigint') {
        const bv =
          typeof raw === 'bigint'
            ? raw
            : !fromJson && typeof raw === 'number' && Number.isSafeInteger(raw)
              ? BigInt(raw)
              : undefined;
        if (bv !== undefined && bv === rt.v) return safeJsInt(bv, schema, segs, diags);
        return fastFail(rt, segs, `expected ${JSON.stringify(String(rt.v))}`, 'E4001', diags);
      }
      if (typeof rt.v === 'number') {
        const nv =
          typeof raw === 'number' ? raw : typeof raw === 'bigint' ? Number(raw) : undefined;
        if (nv === rt.v) return nv;
        return fastFail(rt, segs, `expected ${JSON.stringify(String(rt.v))}`, 'E4001', diags);
      }
      if (raw === rt.v) return raw;
      return fastFail(rt, segs, `expected ${JSON.stringify(String(rt.v))}`, 'E4001', diags);
    }
    case 'range': {
      if (rt.base === 'int') {
        let bv: bigint | undefined;
        if (typeof raw === 'bigint') bv = raw;
        else if (!fromJson && typeof raw === 'number' && Number.isSafeInteger(raw))
          bv = BigInt(raw);
        if (bv === undefined) return fastFail(rt, segs, 'expected int in range', 'E4001', diags);
        const okHi = rt.excl ? bv < rt.hi : bv <= rt.hi;
        if (bv >= rt.lo && okHi) return safeJsInt(bv, schema, segs, diags);
        return fastFail(
          rt,
          segs,
          `out of range ${rt.lo}..${rt.excl ? '<' : ''}${rt.hi}`,
          'E4001',
          diags,
        );
      } else {
        let nv: number | undefined;
        if (typeof raw === 'number' && Number.isFinite(raw)) nv = Object.is(raw, -0) ? 0 : raw;
        else if (
          typeof raw === 'bigint' &&
          BigInt(Number(raw)) === raw &&
          Number.isFinite(Number(raw))
        ) {
          nv = Number(raw);
        }
        if (nv === undefined) return fastFail(rt, segs, 'expected float in range', 'E4001', diags);
        const okHi = rt.excl ? nv < rt.hi : nv <= rt.hi;
        if (nv >= rt.lo && okHi) return nv;
        return fastFail(
          rt,
          segs,
          `out of range ${rt.lo}..${rt.excl ? '<' : ''}${rt.hi}`,
          'E4001',
          diags,
        );
      }
    }
    case 'pattern': {
      if (typeof raw === 'string' && rt.re.test(raw)) return raw;
      return fastFail(rt, segs, `does not match /${rt.src}/`, 'E4001', diags);
    }
    case 'arr': {
      if (!Array.isArray(raw)) return fastFail(rt, segs, 'expected array', 'E4001', diags);
      if (
        rt.lo !== undefined &&
        (raw.length < rt.lo || (rt.hi !== undefined && raw.length > rt.hi))
      ) {
        return fastFail(
          rt,
          segs,
          `array size ${raw.length} outside ${rt.lo}..${rt.hi}`,
          'E4001',
          diags,
        );
      }
      const elemSchema = schema?.meta.elemSchema;
      const out: unknown[] = [];
      for (let i = 0; i < raw.length; i++) {
        try {
          out.push(validateFast(raw[i], rt.elem, elemSchema, [...segs, i], diags, fromJson));
        } catch (err) {
          if (!(err instanceof FastTaint)) throw err;
        }
      }
      return out;
    }
    case 'map': {
      let entries: [string, unknown][];
      if (raw && typeof raw === 'object' && (raw as any).__jobj) {
        entries = (raw as any).entries;
      } else if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
        entries = Object.entries(raw as Record<string, unknown>).filter(([, v]) => v !== undefined);
      } else {
        return fastFail(rt, segs, 'expected map', 'E4001', diags);
      }
      const out: Record<string, unknown> = {};
      for (const [k, v] of entries) {
        try {
          validateFast(k, rt.key, schema?.meta.keySchema, segs, diags, false);
        } catch (err) {
          if (err instanceof FastTaint) continue;
          throw err;
        }
        try {
          out[k] = validateFast(
            v,
            rt.val,
            schema?.meta.valSchema,
            [...segs, mapKey(k)],
            diags,
            fromJson,
          );
        } catch (err) {
          if (!(err instanceof FastTaint)) throw err;
        }
      }
      return out;
    }
    case 'rec': {
      let entries: [string, unknown][];
      if (raw && typeof raw === 'object' && (raw as any).__jobj) {
        entries = (raw as any).entries;
      } else if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
        entries = Object.entries(raw as Record<string, unknown>).filter(([, v]) => v !== undefined);
      } else {
        diags.push({ severity: 'error', message: 'expected record', segs, code: 'E4001' });
        throw new FastTaint();
      }
      const supplied = new Map<string, unknown>(entries);
      const declared = new Set<string>(rt.members.map((mem: any) => mem.name));
      const out: Record<string, unknown> = {};
      const props = schema?.meta.propSchemas;
      for (const [k, v] of entries) {
        if (!declared.has(k)) {
          if (rt.open) out[k] = fromJson ? coreRawToPlain(v) : v;
          else {
            diags.push({
              severity: 'error',
              message: `undeclared member ${k} on closed record${rt.name ? ' ' + rt.name : ''}`,
              segs: [...segs, k],
              code: 'E4003',
            });
          }
        }
      }
      for (const mem of rt.members) {
        if (!supplied.has(mem.name)) {
          if (mem.kind !== 'opt') {
            diags.push({
              severity: 'error',
              message: `required member ${mem.name} missing`,
              segs: [...segs, mem.name],
              code: 'E4002',
            });
          }
          continue;
        }
        const rawV = supplied.get(mem.name);
        const memSchema = props ? unwrapOptionalDefault(props[mem.name]) : undefined;
        const ty = mem.conj ?? [mem.type];
        try {
          let resV = rawV;
          for (const subTy of ty) {
            resV = validateFast(resV, subTy, memSchema, [...segs, mem.name], diags, fromJson);
          }
          out[mem.name] = resV;
        } catch (err) {
          if (!(err instanceof FastTaint)) throw err;
        }
      }
      return out;
    }
    case 'union': {
      const leaves = leafRecs(rt);
      const isObjLike = raw !== null && typeof raw === 'object' && !Array.isArray(raw);
      if (isObjLike && leaves.length > 0) {
        const entryMap = new Map<string, unknown>(
          (raw as any).__jobj
            ? (raw as any).entries
            : Object.entries(raw as Record<string, unknown>).filter(([, v]) => v !== undefined),
        );
        const route = (cands: RT[]): RT | null => {
          if (cands.length <= 1) return cands[0] ?? null;
          const names = cands[0].members
            .map((mem: any) => mem.name as string)
            .filter((n: string) => cands.every((l) => fastSetOf(l, n) !== null));
          for (const n of names) {
            if (!entryMap.has(n)) continue;
            const mv = entryMap.get(n);
            const kept = cands.filter((l) => fastSetOf(l, n)!.some((v) => fastLitEq(mv, v)));
            if (kept.length >= 1 && kept.length < cands.length) {
              const r = route(kept);
              if (r) return r;
            }
          }
          return null;
        };
        const leaf = route(leaves);
        if (leaf) {
          const armSchema = schema?.meta.arms?.find(
            (a) => a.meta.name && a.meta.name === leaf.name,
          );
          return validateFast(raw, leaf, armSchema, segs, diags, fromJson);
        }
        return fastFail(rt, segs, 'no union arm matches discriminant', 'E4001', diags);
      }
      for (let i = 0; i < rt.arms.length; i++) {
        if (fastKindMatches(raw, rt.arms[i])) {
          const armSchema = schema?.meta.nullableInner ?? schema?.meta.arms?.[i];
          return validateFast(raw, rt.arms[i], armSchema, segs, diags, fromJson);
        }
      }
      return fastFail(rt, segs, 'no union arm matches', 'E4001', diags);
    }
    case 'isectN': {
      let out = raw;
      for (let i = 0; i < rt.arms.length; i++) {
        out = validateFast(raw, rt.arms[i], schema?.meta.arms?.[i], segs, diags, fromJson);
      }
      return out;
    }
    case 'any':
      return raw;
    default:
      return fastFail(rt, segs, `unsupported fast type ${rt.t}`, 'E4001', diags);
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

// Schema-guided conversion from JS host input -> CoreValue
function jsToCoreValue(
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
      const hasIntArm = s.meta.arms.some((a) => isIntBased(a));
      const hasFloatArm = s.meta.arms.some((a) => isFloatBased(a));
      if (hasIntArm && !hasFloatArm && Number.isSafeInteger(val)) {
        return { k: 'int', v: BigInt(val) };
      }
      if (hasIntArm && Number.isSafeInteger(val)) return { k: 'int', v: BigInt(val) };
    }
    return { k: 'float', v: Object.is(val, -0) ? 0 : val };
  }
  if (Array.isArray(val)) {
    const s = schema ? resolveSchemaTarget(schema, schemasByName) : undefined;
    const elem = s?.meta.elemSchema;
    return {
      k: 'array',
      items: val.map((it) => jsToCoreValue(it, elem, schemasByName)),
    };
  }
  if (typeof val === 'object') {
    const s = schema ? resolveSchemaTarget(schema, schemasByName) : undefined;
    const entries: [string, CoreValue][] = [];
    for (const [k, v] of Object.entries(val as Record<string, unknown>)) {
      if (v === undefined) continue;
      const memberSchema = s?.meta.propSchemas?.[k] ?? s?.meta.valSchema;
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
  const seen = new Set<TSchema<any, any, any>>();
  while (!seen.has(cur)) {
    seen.add(cur);
    if (cur.meta.kind === 'optional' || cur.meta.kind === 'default' || cur.meta.kind === 'refine') {
      if (cur.meta.innerSchema) {
        cur = cur.meta.innerSchema;
        continue;
      }
    }
    if (cur.meta.kind === 'reftype') {
      const hit =
        cur.meta.refTarget ??
        (cur.meta.refTargetName ? schemasByName.get(cur.meta.refTargetName) : undefined);
      if (hit) {
        cur = hit;
        continue;
      }
    }
    if (cur.meta.kind === 'nullable' && cur.meta.nullableInner) {
      cur = cur.meta.nullableInner;
      continue;
    }
    break;
  }
  return cur;
}

// Convert CoreValue -> JS host value, enforcing JS safe integer boundary for Type.Integer/Uint
function coreValueToHost(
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
        (s?.meta.kind === 'union' &&
          s.meta.arms?.some((a) => resolveSchemaTarget(a, schemasByName).meta.bigint));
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
    case 'array':
      return val.items.map((it, idx) =>
        coreValueToHost(it, s?.meta.elemSchema, schemasByName, [...segs, idx], overflowIssues),
      );
    case 'object': {
      const out: Record<string, unknown> = {};
      for (const [k, child] of val.entries) {
        const childSchema =
          s?.meta.propSchemas?.[k] ?? s?.meta.derivedTypes?.[k] ?? s?.meta.valSchema;
        const childSeg: Seg = s?.meta.kind === 'map' ? mapKey(k) : k;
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
  private readonly fastRootRt: RT | undefined;
  private readonly stdOpts: StandardOptions;

  constructor(
    compiledModel: CompiledModel,
    envelope: IrEnvelope,
    rootSchema: TSchema<In, Out, any>,
    schemasByName: Map<string, TSchema<any, any, any>>,
    anonRootName: string | undefined,
    defaultEngineMode: 'auto' | 'core',
    pureStructural: boolean,
    fastRootRt: RT | undefined,
    stdOpts: StandardOptions = {},
  ) {
    this.compiledModel = compiledModel;
    this.envelope = envelope;
    this.rootSchema = rootSchema;
    this.schemasByName = schemasByName;
    this.anonRootName = anonRootName;
    this.defaultEngineMode = defaultEngineMode;
    this.isPureStructural = pureStructural;
    this.fastRootRt = fastRootRt;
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
    let outVal: unknown;
    try {
      outVal = validateFast(raw, this.fastRootRt, this.rootSchema, [], fastDiags, fromJson);
    } catch (err) {
      if (!(err instanceof FastTaint)) throw err;
    }
    if (fastDiags.length > 0) {
      const asSemanticDiags: Diag[] = fastDiags.map((d) => ({
        severity: d.severity,
        ...(d.id !== undefined ? { id: d.id } : {}),
        message: d.message,
        path: pathStr(['$', ...d.segs]),
        code: d.code,
      }));
      const sorted = sortDiags(asSemanticDiags);
      const issues: SchemaIssue[] = sorted.map((sd) => ({
        ...(sd.code !== undefined ? { code: sd.code } : {}),
        ...(sd.id !== undefined ? { id: sd.id } : {}),
        severity: sd.severity as IrSeverity,
        message: sd.message,
        path: normalizePathSegments(sd.path),
        decl_path: normalizeTracePath(sd.path),
      }));
      return {
        ok: false,
        issues,
        warnings: issues.filter((i) => i.severity !== 'error'),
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
    const res = this.compiledModel.evaluate({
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
    if (mode === 'auto' && this.isPureStructural && this.fastRootRt) {
      if (input === undefined || typeof input === 'function' || typeof input === 'symbol') {
        const coreInput: CoreInput = {
          kind: 'value',
          value: jsToCoreValue(input, this.rootSchema, this.schemasByName),
        };
        return this.runCore(coreInput);
      }
      return this.runFast(input, false);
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
    if (mode === 'auto' && this.isPureStructural && this.fastRootRt) {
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
      return this.runFast(parsed, true);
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
      this.fastRootRt,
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
    const fastRootRt =
      pure && inputDecl ? res.model.linkedEntry.env.resolve(inputDecl.type) : undefined;
    return new CompiledSchema<In, Out>(
      res.model,
      envelope,
      rootSchema as TSchema<In, Out, any>,
      schemasByName,
      anonRootName,
      engineMode,
      pure,
      fastRootRt,
    );
  },

  validateIr(envelope: IrEnvelope): CoreDiagnostic[] {
    return validateIrEnvelope(envelope);
  },
};
