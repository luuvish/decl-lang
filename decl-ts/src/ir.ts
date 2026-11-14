/**
 * Portable Semantic IR (`decl-ir/v1`): syntax-free, file-free declaration and
 * module-graph interchange format for Decl (docs/design/06_stage1_semantic_core.md).
 */
import type {
  Annotation,
  Decl,
  ElseTail,
  Expr,
  Loc,
  MemberAst,
  TemplateParts,
  TypeAst,
} from './ast.ts';
import { checkSurface } from './checker.ts';
import { basename, dirname, relative, resolvePath } from './host.ts';
import { loadModules } from './module.ts';
import { openPackageUniverse, verifyLock } from './package.ts';
import { parseSource } from './parse.ts';
import { readJson, sortDiags } from './semantics.ts';
import type { Diag } from './semantics.ts';

/** Current portable IR wire version. */
export const IR_VERSION = '1.0';

/** 1-based provenance metadata carried by IR nodes when lowered from source. */
export type IrOrigin = {
  source: string;
  line?: number;
  col?: number;
  end_line?: number;
  end_col?: number;
};

/** Lossless tagged scalar literal in `decl-ir/v1`. */
export type IrScalar =
  | { k: 'int'; v: string }
  | { k: 'float'; v: string }
  | { k: 'bool'; v: boolean }
  | { k: 'string'; v: string }
  | { k: 'null' };

/** Lossless range / array bound in `decl-ir/v1`. */
export type IrBound =
  { k: 'int'; v: string } | { k: 'float'; v: string } | { k: 'const'; name: string };

/** Template string part in `decl-ir/v1`. */
export type IrTemplatePart = { k: 'text'; v: string } | { k: 'expr'; expr: IrExpr };

/** Diagnostic severity level. */
export type IrSeverity = 'error' | 'warn' | 'info';

/** Constraint/type failure tail in `decl-ir/v1`. */
export type IrElseTail =
  | { t: 'inline'; severity: IrSeverity; template: IrTemplatePart[] }
  | { t: 'ref'; name: string; args: IrExpr[] };

/** Metadata annotation attached to a declaration or member. */
export type IrAnnotation = { name: string; args: IrExpr[]; origin?: IrOrigin };

/** Portable type representation in `decl-ir/v1`. */
export type IrType =
  | { k: 'prim'; name: 'int' | 'uint' | 'float' | 'bool' | 'string' | 'null' }
  | { k: 'lit'; value: IrScalar }
  | { k: 'range'; lo: IrBound; hi: IrBound; excl: boolean }
  | { k: 'pattern'; re: string }
  | { k: 'record'; members: IrMember[]; open: boolean }
  | { k: 'map'; key: IrType; val: IrType }
  | { k: 'array'; elem: IrType; lo?: IrBound; hi?: IrBound; excl?: boolean }
  | { k: 'union'; arms: IrType[] }
  | { k: 'isect'; arms: IrType[] }
  | { k: 'func'; params: IrType[]; ret: IrType }
  | { k: 'named'; name: string; args: IrType[]; preds?: IrExpr[]; ext?: IrType };

/** Explicit record member representation in `decl-ir/v1`. */
export type IrMember = IrMemberBody & { annotations?: IrAnnotation[]; origin?: IrOrigin };
type IrMemberBody =
  | { m: 'required'; name: string; type: IrType }
  | { m: 'optional'; name: string; type: IrType }
  | { m: 'defaulted'; name: string; type: IrType; expr: IrExpr }
  | { m: 'derived'; name: string; type?: IrType; expr: IrExpr }
  | { m: 'hidden'; name: string; type?: IrType; expr: IrExpr }
  | { m: 'context'; variable: '$parent' | '$root' | '$key'; type: IrType }
  | { m: 'assert'; name: string; cond: IrExpr; tail?: IrElseTail }
  | { m: 'when'; cond: IrExpr; body: IrMember[] };

/** Comprehension generator clause. */
export type IrForClause = { v: string; iter: IrExpr; filters: IrExpr[] };

/** Object literal entry. */
export type IrObjEntry =
  { kind: 'kv'; key: string; val: IrExpr } | { kind: 'spread'; expr: IrExpr };

/** Array literal item. */
export type IrArrItem = { spread: boolean; expr: IrExpr };

/** Match expression arm. */
export type IrMatchArm = { v: string; type?: IrType; body: IrExpr };

/** Syntax-free expression representation in `decl-ir/v1` (no `paren` node). */
export type IrExpr =
  | { e: 'lit'; value: IrScalar }
  | { e: 'quantity'; num: string; unit: string }
  | { e: 'template'; parts: IrTemplatePart[] }
  | { e: 'name'; name: string }
  | { e: 'ctx'; name: '$this' | '$parent' | '$root' | '$key' | '$path' }
  | { e: 'referrers'; type: string; member: string }
  | { e: 'obj'; entries: IrObjEntry[] }
  | { e: 'arr'; items: IrArrItem[] }
  | { e: 'comp'; head: IrExpr; clauses: IrForClause[] }
  | { e: 'mapcomp'; key: IrExpr; val: IrExpr; clauses: IrForClause[] }
  | { e: 'bin'; op: string; l: IrExpr; r: IrExpr }
  | { e: 'un'; op: string; x: IrExpr }
  | { e: 'if'; c: IrExpr; t: IrExpr; f: IrExpr }
  | { e: 'lambda'; params: string[]; body: IrExpr }
  | { e: 'call'; fn: IrExpr; args: IrExpr[] }
  | { e: 'member'; x: IrExpr; name: string; safe?: boolean }
  | { e: 'index'; x: IrExpr; i: IrExpr }
  | { e: 'with'; base: IrExpr; patch: IrExpr }
  | { e: 'pattern'; re: string }
  | { e: 'match'; subject: IrExpr; arms: IrMatchArm[] };

/** Import/re-export item. */
export type IrImportItem = { name: string; as?: string };

/** Portable declaration representation in `decl-ir/v1`. */
export type IrDecl = IrDeclBody & {
  exported?: boolean;
  annotations?: IrAnnotation[];
  origin?: IrOrigin;
};
type IrDeclBody =
  | {
      d: 'type';
      name: string;
      params?: { name: string; type?: IrType }[];
      type: IrType;
      tail?: IrElseTail;
    }
  | { d: 'const'; name: string; type?: IrType; expr: IrExpr }
  | {
      d: 'func';
      name: string;
      params: { name: string; type: IrType }[];
      ret?: IrType;
      body: IrExpr;
    }
  | { d: 'output'; name: string; type: IrType; expr: IrExpr }
  | { d: 'input'; name: string; type: IrType; fallback?: IrExpr }
  | {
      d: 'diagnostic';
      name: string;
      params: { name: string; type: IrType }[];
      severity: IrSeverity;
      template: IrTemplatePart[];
    }
  | { d: 'dimension'; name: string; terms?: { name: string; exp: number }[] }
  | { d: 'unit'; name: string; dim?: string; factor?: IrExpr; base?: string }
  | { d: 'import'; from: string; names?: IrImportItem[]; ns?: string }
  | { d: 're_export'; from: string; names: IrImportItem[] };

/** Self-contained module in an `IrEnvelope`. */
export type IrModule = {
  id: string;
  declarations: IrDecl[];
  origin?: IrOrigin;
};

/** Top-level `decl-ir/v1` envelope. */
export type IrEnvelope = {
  ir_version: string;
  entry: string;
  modules: IrModule[];
  extensions: string[];
};

/** Report entry matching §12.2 field order (`file, code, id, severity, message, path, location`). */
export type CoreDiagnostic = {
  file: string;
  code?: string;
  id?: string;
  severity: IrSeverity;
  message: string;
  path: string;
  location?: { file: string; line: number; col: number };
};

/** Result of parsing or lowering into `decl-ir/v1`. */
export type IrParseResult = {
  ok: boolean;
  envelope?: IrEnvelope;
  diagnostics: CoreDiagnostic[];
};

const INT_LEX_RE = /^-?(?:0|[1-9][0-9]*)$/;
const FLOAT_LEX_RE = /^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+(?:[eE][+-]?[0-9]+)?|[eE][+-]?[0-9]+)$/;
const NUM_LEX_RE = /^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$/;

const PRIM_NAMES = new Set(['int', 'uint', 'float', 'bool', 'string', 'null']);
const CTX_NAMES = new Set(['$this', '$parent', '$root', '$key', '$path']);
const DECL_CTX_VARS = new Set(['$parent', '$root', '$key']);
const SEVERITIES = new Set(['error', 'warn', 'info']);

/** Format a finite JS number using Decl's canonical float lexeme rule (always contains `.` or `e`/`E`). */
export function canonicalFloat(n: number): string {
  if (!Number.isFinite(n)) throw new Error('non-finite float');
  const norm = Object.is(n, -0) ? 0 : n;
  const s = String(norm);
  return /[.eE]/.test(s) ? s : `${s}.0`;
}

/** Build a §12.2 diagnostic object in canonical key order (`file, code, id, severity, message, path, location`). */
export function makeCoreDiagnostic(
  file: string,
  severity: IrSeverity,
  message: string,
  path: string,
  opts?: { code?: string; id?: string; location?: { file: string; line: number; col: number } },
): CoreDiagnostic {
  const out: CoreDiagnostic = { file } as CoreDiagnostic;
  if (opts?.code) out.code = opts.code;
  if (opts?.id) out.id = opts.id;
  out.severity = severity;
  out.message = message;
  out.path = path;
  if (opts?.location) out.location = opts.location;
  return out;
}

/** Format an internal `Diag` into a §12.2 `CoreDiagnostic`. */
export function diagToCoreDiagnostic(file: string, d: Diag): CoreDiagnostic {
  return makeCoreDiagnostic(file, d.severity as IrSeverity, d.message, d.path, {
    code: d.code,
    id: d.id,
    location: d.loc ? { file, line: d.loc.sl + 1, col: d.loc.sc + 1 } : undefined,
  });
}

function locToOrigin(loc: Loc | undefined, source: string | undefined): IrOrigin | undefined {
  if (!source) return undefined;
  if (!loc) return { source };
  return {
    source,
    line: loc.sl + 1,
    col: loc.sc + 1,
    end_line: loc.el + 1,
    end_col: loc.ec + 1,
  };
}

function originToLoc(origin: IrOrigin | undefined): Loc | undefined {
  if (!origin || origin.line === undefined || origin.col === undefined) return undefined;
  return {
    sl: origin.line - 1,
    sc: origin.col - 1,
    el: (origin.end_line ?? origin.line) - 1,
    ec: (origin.end_col ?? origin.col) - 1,
  };
}

function scalarFromRaw(v: unknown): IrScalar {
  if (v === null) return { k: 'null' };
  if (typeof v === 'boolean') return { k: 'bool', v };
  if (typeof v === 'bigint') return { k: 'int', v: v.toString() };
  if (typeof v === 'number') return { k: 'float', v: canonicalFloat(v) };
  if (typeof v === 'string') return { k: 'string', v };
  throw new Error(`unexpected literal scalar: ${typeof v}`);
}

function scalarToRaw(s: IrScalar): unknown {
  switch (s.k) {
    case 'null':
      return null;
    case 'bool':
      return s.v;
    case 'int':
      return BigInt(s.v);
    case 'float':
      return Number(s.v);
    case 'string':
      return s.v;
  }
}

function boundFromRaw(v: unknown, fromArray = false): IrBound {
  if (typeof v === 'string') return { k: 'const', name: v };
  if (typeof v === 'bigint') return { k: 'int', v: v.toString() };
  if (typeof v === 'number') {
    if (fromArray && Number.isInteger(v)) return { k: 'int', v: String(v) };
    return { k: 'float', v: canonicalFloat(v) };
  }
  throw new Error(`unexpected bound: ${typeof v}`);
}

function boundToRaw(b: IrBound): bigint | number | string {
  switch (b.k) {
    case 'const':
      return b.name;
    case 'int':
      return BigInt(b.v);
    case 'float':
      return Number(b.v);
  }
}

function astToIrTemplate(parts: TemplateParts): IrTemplatePart[] {
  return parts.map((p) =>
    typeof p === 'string' ? { k: 'text', v: p } : { k: 'expr', expr: astToIrExpr(p) },
  );
}

function irToAstTemplate(parts: IrTemplatePart[]): TemplateParts {
  return parts.map((p) => (p.k === 'text' ? p.v : irToAstExpr(p.expr)));
}

function astToIrTail(tail: ElseTail): IrElseTail {
  if (tail.t === 'inline') {
    return {
      t: 'inline',
      severity: tail.severity as IrSeverity,
      template: astToIrTemplate(tail.template),
    };
  }
  return { t: 'ref', name: tail.name, args: tail.args.map(astToIrExpr) };
}

function irToAstTail(tail: IrElseTail): ElseTail {
  if (tail.t === 'inline') {
    return {
      t: 'inline',
      severity: tail.severity,
      template: irToAstTemplate(tail.template),
    };
  }
  return { t: 'ref', name: tail.name, args: tail.args.map(irToAstExpr) };
}

function astToIrAnn(a: Annotation, source?: string): IrAnnotation {
  const out: IrAnnotation = { name: a.name, args: a.args.map(astToIrExpr) };
  const orig = locToOrigin(a.loc, source);
  if (orig) out.origin = orig;
  return out;
}

function irToAstAnn(a: IrAnnotation): Annotation {
  const out: Annotation = { name: a.name, args: a.args.map(irToAstExpr) };
  const loc = originToLoc(a.origin);
  if (loc) out.loc = loc;
  return out;
}

function astToIrExpr(expr: Expr): IrExpr {
  switch (expr.e) {
    case 'paren':
      return astToIrExpr(expr.x);
    case 'lit':
      return { e: 'lit', value: scalarFromRaw(expr.v) };
    case 'unitlit':
      return { e: 'quantity', num: canonicalFloat(expr.num), unit: expr.unit };
    case 'template':
      return { e: 'template', parts: astToIrTemplate(expr.parts) };
    case 'name':
      return { e: 'name', name: expr.name };
    case 'ctx':
      return { e: 'ctx', name: expr.name as '$this' | '$parent' | '$root' | '$key' | '$path' };
    case 'referrers':
      return { e: 'referrers', type: expr.type, member: expr.member };
    case 'obj':
      return {
        e: 'obj',
        entries: expr.entries.map((en) =>
          en.key === '...' && en.val.e === 'spread'
            ? { kind: 'spread', expr: astToIrExpr(en.val.expr) }
            : { kind: 'kv', key: en.key, val: astToIrExpr(en.val) },
        ),
      };
    case 'spread':
      return astToIrExpr(expr.expr);
    case 'arr':
      return {
        e: 'arr',
        items: expr.items.map((it) => ({ spread: it.spread, expr: astToIrExpr(it.expr) })),
      };
    case 'comp':
      return {
        e: 'comp',
        head: astToIrExpr(expr.head),
        clauses: expr.clauses.map((c) => ({
          v: c.v,
          iter: astToIrExpr(c.iter),
          filters: c.filters.map(astToIrExpr),
        })),
      };
    case 'mapcomp':
      return {
        e: 'mapcomp',
        key: astToIrExpr(expr.key),
        val: astToIrExpr(expr.val),
        clauses: expr.clauses.map((c) => ({
          v: c.v,
          iter: astToIrExpr(c.iter),
          filters: c.filters.map(astToIrExpr),
        })),
      };
    case 'bin':
      return { e: 'bin', op: expr.op, l: astToIrExpr(expr.l), r: astToIrExpr(expr.r) };
    case 'un':
      return { e: 'un', op: expr.op, x: astToIrExpr(expr.x) };
    case 'if':
      return { e: 'if', c: astToIrExpr(expr.c), t: astToIrExpr(expr.t), f: astToIrExpr(expr.f) };
    case 'lambda':
      return { e: 'lambda', params: [...expr.params], body: astToIrExpr(expr.body) };
    case 'call':
      return { e: 'call', fn: astToIrExpr(expr.fn), args: expr.args.map(astToIrExpr) };
    case 'member': {
      const out: IrExpr = { e: 'member', x: astToIrExpr(expr.x), name: expr.name };
      if (expr.safe) out.safe = true;
      return out;
    }
    case 'index':
      return { e: 'index', x: astToIrExpr(expr.x), i: astToIrExpr(expr.i) };
    case 'with':
      return { e: 'with', base: astToIrExpr(expr.base), patch: astToIrExpr(expr.patch) };
    case 'pattern':
      return { e: 'pattern', re: expr.re };
    case 'match':
      return {
        e: 'match',
        subject: astToIrExpr(expr.subject),
        arms: expr.arms.map((a) => ({
          v: a.v,
          ...(a.type ? { type: astToIrType(a.type) } : {}),
          body: astToIrExpr(a.body),
        })),
      };
  }
}

function irToAstExpr(expr: IrExpr): Expr {
  switch (expr.e) {
    case 'lit':
      return { e: 'lit', v: scalarToRaw(expr.value) };
    case 'quantity':
      return { e: 'unitlit', num: Number(expr.num), unit: expr.unit };
    case 'template':
      return { e: 'template', parts: irToAstTemplate(expr.parts) };
    case 'name':
      return { e: 'name', name: expr.name };
    case 'ctx':
      return { e: 'ctx', name: expr.name };
    case 'referrers':
      return { e: 'referrers', type: expr.type, member: expr.member };
    case 'obj':
      return {
        e: 'obj',
        entries: expr.entries.map((en) =>
          en.kind === 'spread'
            ? { key: '...', val: { e: 'spread', expr: irToAstExpr(en.expr) } }
            : { key: en.key, val: irToAstExpr(en.val) },
        ),
      };
    case 'arr':
      return {
        e: 'arr',
        items: expr.items.map((it) => ({ spread: it.spread, expr: irToAstExpr(it.expr) })),
      };
    case 'comp':
      return {
        e: 'comp',
        head: irToAstExpr(expr.head),
        clauses: expr.clauses.map((c) => ({
          v: c.v,
          iter: irToAstExpr(c.iter),
          filters: c.filters.map(irToAstExpr),
        })),
      };
    case 'mapcomp':
      return {
        e: 'mapcomp',
        key: irToAstExpr(expr.key),
        val: irToAstExpr(expr.val),
        clauses: expr.clauses.map((c) => ({
          v: c.v,
          iter: irToAstExpr(c.iter),
          filters: c.filters.map(irToAstExpr),
        })),
      };
    case 'bin':
      return { e: 'bin', op: expr.op, l: irToAstExpr(expr.l), r: irToAstExpr(expr.r) };
    case 'un':
      return { e: 'un', op: expr.op, x: irToAstExpr(expr.x) };
    case 'if':
      return { e: 'if', c: irToAstExpr(expr.c), t: irToAstExpr(expr.t), f: irToAstExpr(expr.f) };
    case 'lambda':
      return { e: 'lambda', params: [...expr.params], body: irToAstExpr(expr.body) };
    case 'call':
      return { e: 'call', fn: irToAstExpr(expr.fn), args: expr.args.map(irToAstExpr) };
    case 'member':
      return {
        e: 'member',
        x: irToAstExpr(expr.x),
        name: expr.name,
        ...(expr.safe ? { safe: true } : {}),
      };
    case 'index':
      return { e: 'index', x: irToAstExpr(expr.x), i: irToAstExpr(expr.i) };
    case 'with':
      return { e: 'with', base: irToAstExpr(expr.base), patch: irToAstExpr(expr.patch) };
    case 'pattern':
      return { e: 'pattern', re: expr.re };
    case 'match':
      return {
        e: 'match',
        subject: irToAstExpr(expr.subject),
        arms: expr.arms.map((a) => ({
          v: a.v,
          ...(a.type ? { type: irToAstType(a.type) } : {}),
          body: irToAstExpr(a.body),
        })),
      };
  }
}

function astToIrMember(mem: MemberAst, source?: string): IrMember {
  let out: IrMember;
  switch (mem.m) {
    case 'value':
      if (mem.dflt !== undefined) {
        out = {
          m: 'defaulted',
          name: mem.name,
          type: astToIrType(mem.type, source),
          expr: astToIrExpr(mem.dflt),
        };
      } else if (mem.opt) {
        out = { m: 'optional', name: mem.name, type: astToIrType(mem.type, source) };
      } else {
        out = { m: 'required', name: mem.name, type: astToIrType(mem.type, source) };
      }
      break;
    case 'derived':
      out = {
        m: mem.hidden ? 'hidden' : 'derived',
        name: mem.name,
        ...(mem.type ? { type: astToIrType(mem.type, source) } : {}),
        expr: astToIrExpr(mem.expr),
      };
      break;
    case 'context':
      out = {
        m: 'context',
        variable: mem.variable as '$parent' | '$root' | '$key',
        type: astToIrType(mem.type, source),
      };
      break;
    case 'assert':
      out = {
        m: 'assert',
        name: mem.name,
        cond: astToIrExpr(mem.cond),
        ...(mem.tail ? { tail: astToIrTail(mem.tail) } : {}),
      };
      break;
    case 'when':
      out = {
        m: 'when',
        cond: astToIrExpr(mem.cond),
        body: mem.body.map((b) => astToIrMember(b, source)),
      };
      break;
  }
  if (mem.annotations?.length) out.annotations = mem.annotations.map((a) => astToIrAnn(a, source));
  const orig = locToOrigin(mem.loc, source);
  if (orig) out.origin = orig;
  return out;
}

function irToAstMember(mem: IrMember): MemberAst {
  let out: MemberAst;
  switch (mem.m) {
    case 'required':
      out = { m: 'value', name: mem.name, opt: false, type: irToAstType(mem.type) };
      break;
    case 'optional':
      out = { m: 'value', name: mem.name, opt: true, type: irToAstType(mem.type) };
      break;
    case 'defaulted':
      out = {
        m: 'value',
        name: mem.name,
        opt: true,
        type: irToAstType(mem.type),
        dflt: irToAstExpr(mem.expr),
      };
      break;
    case 'derived':
      out = {
        m: 'derived',
        name: mem.name,
        ...(mem.type ? { type: irToAstType(mem.type) } : {}),
        expr: irToAstExpr(mem.expr),
      };
      break;
    case 'hidden':
      out = {
        m: 'derived',
        name: mem.name,
        ...(mem.type ? { type: irToAstType(mem.type) } : {}),
        expr: irToAstExpr(mem.expr),
        hidden: true,
      };
      break;
    case 'context':
      out = { m: 'context', variable: mem.variable, type: irToAstType(mem.type) };
      break;
    case 'assert':
      out = {
        m: 'assert',
        name: mem.name,
        cond: irToAstExpr(mem.cond),
        ...(mem.tail ? { tail: irToAstTail(mem.tail) } : {}),
      };
      break;
    case 'when':
      out = {
        m: 'when',
        cond: irToAstExpr(mem.cond),
        body: mem.body.map(irToAstMember),
      };
      break;
  }
  if (mem.annotations?.length) out.annotations = mem.annotations.map(irToAstAnn);
  const loc = originToLoc(mem.origin);
  if (loc) out.loc = loc;
  return out;
}

function astToIrType(t: TypeAst, source?: string): IrType {
  switch (t.k) {
    case 'prim':
      return { k: 'prim', name: t.name as 'int' | 'uint' | 'float' | 'bool' | 'string' | 'null' };
    case 'lit':
      return { k: 'lit', value: scalarFromRaw(t.v) };
    case 'range':
      return { k: 'range', lo: boundFromRaw(t.lo), hi: boundFromRaw(t.hi), excl: t.excl };
    case 'pattern':
      return { k: 'pattern', re: t.re };
    case 'record':
      return {
        k: 'record',
        members: t.members.map((m) => astToIrMember(m, source)),
        open: t.open,
      };
    case 'map':
      return { k: 'map', key: astToIrType(t.key, source), val: astToIrType(t.val, source) };
    case 'array': {
      const out: IrType = { k: 'array', elem: astToIrType(t.elem, source) };
      if (t.lo !== undefined) out.lo = boundFromRaw(t.lo, true);
      if (t.hi !== undefined) out.hi = boundFromRaw(t.hi, true);
      if (t.excl) out.excl = true;
      return out;
    }
    case 'union':
      return { k: 'union', arms: t.arms.map((a) => astToIrType(a, source)) };
    case 'isect':
      return { k: 'isect', arms: t.arms.map((a) => astToIrType(a, source)) };
    case 'func':
      return {
        k: 'func',
        params: t.params.map((p) => astToIrType(p, source)),
        ret: astToIrType(t.ret, source),
      };
    case 'named': {
      const out: IrType = {
        k: 'named',
        name: t.name,
        args: t.args.map((a) => astToIrType(a, source)),
      };
      if (t.preds?.length) out.preds = t.preds.map(astToIrExpr);
      if (t.ext) out.ext = astToIrType(t.ext, source);
      return out;
    }
  }
}

function irToAstType(t: IrType): TypeAst {
  switch (t.k) {
    case 'prim':
      return { k: 'prim', name: t.name };
    case 'lit':
      return { k: 'lit', v: scalarToRaw(t.value) };
    case 'range':
      return { k: 'range', lo: boundToRaw(t.lo), hi: boundToRaw(t.hi), excl: t.excl };
    case 'pattern':
      return { k: 'pattern', re: t.re };
    case 'record':
      return { k: 'record', members: t.members.map(irToAstMember), open: t.open };
    case 'map':
      return { k: 'map', key: irToAstType(t.key), val: irToAstType(t.val) };
    case 'array': {
      const toNumOrConst = (b: IrBound): number | string =>
        b.k === 'const' ? b.name : Number(b.v);
      const out: TypeAst = { k: 'array', elem: irToAstType(t.elem) };
      if (t.lo !== undefined) out.lo = toNumOrConst(t.lo);
      if (t.hi !== undefined) out.hi = toNumOrConst(t.hi);
      if (t.excl) out.excl = true;
      return out;
    }
    case 'union':
      return { k: 'union', arms: t.arms.map(irToAstType) };
    case 'isect':
      return { k: 'isect', arms: t.arms.map(irToAstType) };
    case 'func':
      return { k: 'func', params: t.params.map(irToAstType), ret: irToAstType(t.ret) };
    case 'named': {
      const out: TypeAst = { k: 'named', name: t.name, args: t.args.map(irToAstType) };
      if (t.preds?.length) out.preds = t.preds.map(irToAstExpr);
      if (t.ext) out.ext = irToAstType(t.ext);
      return out;
    }
  }
}

function astToIrDecl(decl: Decl, source?: string, importRewrites?: Map<string, string>): IrDecl {
  let out: IrDecl;
  switch (decl.d) {
    case 'type': {
      out = {
        d: 'type',
        name: decl.name,
        ...(decl.params?.length
          ? {
              params: decl.params.map((p) => ({
                name: p.name,
                ...(p.type ? { type: astToIrType(p.type, source) } : {}),
              })),
            }
          : {}),
        type: astToIrType(decl.type, source),
        ...(decl.tail ? { tail: astToIrTail(decl.tail) } : {}),
      };
      break;
    }
    case 'const':
      out = {
        d: 'const',
        name: decl.name,
        ...(decl.type ? { type: astToIrType(decl.type, source) } : {}),
        expr: astToIrExpr(decl.expr),
      };
      break;
    case 'func':
      out = {
        d: 'func',
        name: decl.name,
        params: decl.params.map((p) => ({ name: p.name, type: astToIrType(p.type, source) })),
        ...(decl.ret ? { ret: astToIrType(decl.ret, source) } : {}),
        body: astToIrExpr(decl.body),
      };
      break;
    case 'output':
      out = {
        d: 'output',
        name: decl.name,
        type: astToIrType(decl.type, source),
        expr: astToIrExpr(decl.expr),
      };
      break;
    case 'input':
      out = {
        d: 'input',
        name: decl.name,
        type: astToIrType(decl.type, source),
        ...(decl.fallback ? { fallback: astToIrExpr(decl.fallback) } : {}),
      };
      break;
    case 'diagnostic':
      out = {
        d: 'diagnostic',
        name: decl.name,
        params: decl.params.map((p) => ({ name: p.name, type: astToIrType(p.type, source) })),
        severity: decl.severity as IrSeverity,
        template: astToIrTemplate(decl.template),
      };
      break;
    case 'dimension':
      out = {
        d: 'dimension',
        name: decl.name,
        ...(decl.terms !== undefined ? { terms: decl.terms.map((x) => ({ ...x })) } : {}),
      };
      break;
    case 'unit':
      out = {
        d: 'unit',
        name: decl.name,
        ...(decl.dim !== undefined ? { dim: decl.dim } : {}),
        ...(decl.factor !== undefined ? { factor: astToIrExpr(decl.factor) } : {}),
        ...(decl.base !== undefined ? { base: decl.base } : {}),
      };
      break;
    case 'import': {
      const from = importRewrites?.get(decl.from) ?? decl.from;
      out = {
        d: 'import',
        from,
        ...(decl.names !== undefined
          ? { names: decl.names.map((it) => ({ name: it.name, ...(it.as ? { as: it.as } : {}) })) }
          : {}),
        ...(decl.ns !== undefined ? { ns: decl.ns } : {}),
      };
      break;
    }
    case 're_export': {
      const from = importRewrites?.get(decl.from) ?? decl.from;
      out = {
        d: 're_export',
        from,
        names: decl.names.map((it) => ({ name: it.name, ...(it.as ? { as: it.as } : {}) })),
      };
      break;
    }
  }
  if (decl.exported) out.exported = true;
  if (decl.annotations?.length)
    out.annotations = decl.annotations.map((a) => astToIrAnn(a, source));
  const orig = locToOrigin(decl.loc, source);
  if (orig) out.origin = orig;
  return out;
}

function irToAstDecl(decl: IrDecl): Decl {
  let out: Decl;
  switch (decl.d) {
    case 'type':
      out = {
        d: 'type',
        name: decl.name,
        ...(decl.params?.length
          ? {
              params: decl.params.map((p) => ({
                name: p.name,
                ...(p.type ? { type: irToAstType(p.type) } : {}),
              })),
            }
          : {}),
        type: irToAstType(decl.type),
        ...(decl.tail ? { tail: irToAstTail(decl.tail) } : {}),
      };
      break;
    case 'const':
      out = {
        d: 'const',
        name: decl.name,
        ...(decl.type ? { type: irToAstType(decl.type) } : {}),
        expr: irToAstExpr(decl.expr),
      };
      break;
    case 'func':
      out = {
        d: 'func',
        name: decl.name,
        params: decl.params.map((p) => ({ name: p.name, type: irToAstType(p.type) })),
        ...(decl.ret ? { ret: irToAstType(decl.ret) } : {}),
        body: irToAstExpr(decl.body),
      };
      break;
    case 'output':
      out = {
        d: 'output',
        name: decl.name,
        type: irToAstType(decl.type),
        expr: irToAstExpr(decl.expr),
      };
      break;
    case 'input':
      out = {
        d: 'input',
        name: decl.name,
        type: irToAstType(decl.type),
        ...(decl.fallback ? { fallback: irToAstExpr(decl.fallback) } : {}),
      };
      break;
    case 'diagnostic':
      out = {
        d: 'diagnostic',
        name: decl.name,
        params: decl.params.map((p) => ({ name: p.name, type: irToAstType(p.type) })),
        severity: decl.severity,
        template: irToAstTemplate(decl.template),
      };
      break;
    case 'dimension':
      out = {
        d: 'dimension',
        name: decl.name,
        ...(decl.terms !== undefined ? { terms: decl.terms.map((x) => ({ ...x })) } : {}),
      };
      break;
    case 'unit':
      out = {
        d: 'unit',
        name: decl.name,
        ...(decl.dim !== undefined ? { dim: decl.dim } : {}),
        ...(decl.factor !== undefined ? { factor: irToAstExpr(decl.factor) } : {}),
        ...(decl.base !== undefined ? { base: decl.base } : {}),
      };
      break;
    case 'import':
      out = {
        d: 'import',
        from: decl.from,
        ...(decl.names !== undefined
          ? { names: decl.names.map((it) => ({ name: it.name, ...(it.as ? { as: it.as } : {}) })) }
          : {}),
        ...(decl.ns !== undefined ? { ns: decl.ns } : {}),
      };
      break;
    case 're_export':
      out = {
        d: 're_export',
        from: decl.from,
        names: decl.names.map((it) => ({ name: it.name, ...(it.as ? { as: it.as } : {}) })),
      };
      break;
  }
  if (decl.exported) out.exported = true;
  if (decl.annotations?.length) out.annotations = decl.annotations.map(irToAstAnn);
  const loc = originToLoc(decl.origin);
  if (loc) out.loc = loc;
  return out;
}

/** Lower an AST declaration list to an `IrModule`. */
export function astToIrModule(
  id: string,
  decls: Decl[],
  source?: string,
  importRewrites?: Map<string, string>,
): IrModule {
  const mod: IrModule = {
    id,
    declarations: decls.map((d) => astToIrDecl(d, source, importRewrites)),
  };
  if (source) mod.origin = { source };
  return mod;
}

/** Lower an `IrModule` into internal AST declarations (`Decl[]`). */
export function irToDecls(mod: IrModule): Decl[] {
  return mod.declarations.map(irToAstDecl);
}

function stripOriginInAnn(a: IrAnnotation): IrAnnotation {
  return { name: a.name, args: a.args };
}

function stripOriginInMember(m: IrMember): IrMember {
  const { origin: _orig, annotations, ...rest } = m;
  void _orig;
  const out = (
    rest.m === 'when' ? { ...rest, body: rest.body.map(stripOriginInMember) } : { ...rest }
  ) as IrMember;
  if ('type' in out && out.type) out.type = stripOriginInType(out.type);
  if (annotations?.length) out.annotations = annotations.map(stripOriginInAnn);
  return out;
}

function stripOriginInType(t: IrType): IrType {
  switch (t.k) {
    case 'record':
      return { k: 'record', members: t.members.map(stripOriginInMember), open: t.open };
    case 'map':
      return { k: 'map', key: stripOriginInType(t.key), val: stripOriginInType(t.val) };
    case 'array':
      return { ...t, elem: stripOriginInType(t.elem) };
    case 'union':
    case 'isect':
      return { k: t.k, arms: t.arms.map(stripOriginInType) };
    case 'func':
      return { k: 'func', params: t.params.map(stripOriginInType), ret: stripOriginInType(t.ret) };
    case 'named':
      return {
        k: 'named',
        name: t.name,
        args: t.args.map(stripOriginInType),
        ...(t.preds?.length ? { preds: t.preds } : {}),
        ...(t.ext ? { ext: stripOriginInType(t.ext) } : {}),
      };
    default:
      return t;
  }
}

function stripOriginInDecl(d: IrDecl): IrDecl {
  const { origin: _orig, annotations, ...rest } = d;
  void _orig;
  const out = { ...rest } as IrDecl;
  if ('type' in out && out.type) (out as any).type = stripOriginInType(out.type);
  if ('params' in out && out.params) {
    (out as any).params = (out.params as any[]).map((p) => ({
      name: p.name,
      ...(p.type ? { type: stripOriginInType(p.type) } : {}),
    }));
  }
  if ('ret' in out && out.ret) (out as any).ret = stripOriginInType(out.ret);
  if (annotations?.length) out.annotations = annotations.map(stripOriginInAnn);
  return out;
}

/** Return a structurally identical copy of `envelope` with all `origin` provenance fields removed. */
export function stripIrOrigins(envelope: IrEnvelope): IrEnvelope {
  return {
    ir_version: envelope.ir_version,
    entry: envelope.entry,
    modules: envelope.modules.map((m) => ({
      id: m.id,
      declarations: m.declarations.map(stripOriginInDecl),
    })),
    extensions: [...envelope.extensions],
  };
}

// ---------------- validation & wire deserialization ----------------

type JObjRaw = { __jobj: true; entries: [string, unknown][] };

function isJObj(v: unknown): v is JObjRaw {
  return !!v && typeof v === 'object' && (v as any).__jobj === true;
}

function rawObjEntries(v: unknown): [string, unknown][] | null {
  if (isJObj(v)) return v.entries;
  if (v && typeof v === 'object' && !Array.isArray(v)) return Object.entries(v);
  return null;
}

function rawFieldMap(v: unknown): Map<string, unknown> | null {
  const entries = rawObjEntries(v);
  if (!entries) return null;
  const map = new Map<string, unknown>();
  for (const [k, val] of entries) map.set(k, val);
  return map;
}

function isNonEmptyStr(v: unknown): v is string {
  return typeof v === 'string' && v.length > 0;
}

function isPosInt(v: unknown): v is number {
  const n = typeof v === 'bigint' ? Number(v) : v;
  return typeof n === 'number' && Number.isInteger(n) && n >= 1;
}

function toNumInt(v: unknown): number | null {
  if (typeof v === 'bigint') {
    const n = Number(v);
    return Number.isSafeInteger(n) ? n : null;
  }
  if (typeof v === 'number' && Number.isInteger(v)) return v;
  return null;
}

class IrDecoder {
  diags: CoreDiagnostic[] = [];
  file: string;
  constructor(file = '<ir>') {
    this.file = file;
  }
  err(code: string, message: string, path: string): void {
    this.diags.push(makeCoreDiagnostic(this.file, 'error', message, path, { code }));
  }

  readOrigin(v: unknown, path: string): IrOrigin | undefined {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'origin must be an object', path);
      return undefined;
    }
    const source = m.get('source');
    if (!isNonEmptyStr(source)) {
      this.err('E1001', 'origin.source must be a non-empty string', `${path}.source`);
      return undefined;
    }
    const out: IrOrigin = { source };
    for (const k of ['line', 'col', 'end_line', 'end_col'] as const) {
      if (m.has(k) && m.get(k) !== undefined) {
        const raw = m.get(k);
        if (!isPosInt(raw))
          this.err('E1001', `origin.${k} must be a positive integer`, `${path}.${k}`);
        else (out as any)[k] = typeof raw === 'bigint' ? Number(raw) : raw;
      }
    }
    return out;
  }

  readScalar(v: unknown, path: string): IrScalar | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'scalar must be an object', path);
      return null;
    }
    const k = m.get('k');
    if (k === 'null') return { k: 'null' };
    if (k === 'bool') {
      const b = m.get('v');
      if (typeof b !== 'boolean') {
        this.err('E1001', 'bool scalar value must be boolean', `${path}.v`);
        return null;
      }
      return { k: 'bool', v: b };
    }
    if (k === 'string') {
      const s = m.get('v');
      if (typeof s !== 'string') {
        this.err('E1001', 'string scalar value must be string', `${path}.v`);
        return null;
      }
      return { k: 'string', v: s };
    }
    if (k === 'int') {
      const s = m.get('v');
      if (typeof s !== 'string' || !INT_LEX_RE.test(s)) {
        this.err('E1001', `invalid canonical integer scalar: ${String(s)}`, `${path}.v`);
        return null;
      }
      return { k: 'int', v: s };
    }
    if (k === 'float') {
      const s = m.get('v');
      if (typeof s !== 'string' || !FLOAT_LEX_RE.test(s) || !Number.isFinite(Number(s))) {
        this.err('E1001', `invalid canonical float scalar: ${String(s)}`, `${path}.v`);
        return null;
      }
      return { k: 'float', v: s };
    }
    this.err('E1001', `unknown scalar kind: ${String(k)}`, `${path}.k`);
    return null;
  }

  readBound(v: unknown, path: string): IrBound | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'bound must be an object', path);
      return null;
    }
    const k = m.get('k');
    if (k === 'int' || k === 'float') {
      const sc = this.readScalar(v, path);
      return sc && (sc.k === 'int' || sc.k === 'float') ? sc : null;
    }
    if (k === 'const') {
      const name = m.get('name');
      if (!isNonEmptyStr(name)) {
        this.err('E1001', 'const bound name must be a non-empty string', `${path}.name`);
        return null;
      }
      return { k: 'const', name };
    }
    this.err('E1001', `unknown bound kind: ${String(k)}`, `${path}.k`);
    return null;
  }

  readTemplate(v: unknown, path: string): IrTemplatePart[] {
    if (!Array.isArray(v)) {
      this.err('E1001', 'template parts must be an array', path);
      return [];
    }
    const parts: IrTemplatePart[] = [];
    for (let i = 0; i < v.length; i++) {
      const m = rawFieldMap(v[i]);
      if (!m) {
        this.err('E1001', 'template part must be an object', `${path}[${i}]`);
        continue;
      }
      const k = m.get('k');
      if (k === 'text') {
        const val = m.get('v');
        if (typeof val !== 'string')
          this.err('E1001', 'text template part requires string v', `${path}[${i}].v`);
        else parts.push({ k: 'text', v: val });
      } else if (k === 'expr') {
        const expr = this.readExpr(m.get('expr'), `${path}[${i}].expr`);
        if (expr) parts.push({ k: 'expr', expr });
      } else {
        this.err('E1001', `unknown template part kind: ${String(k)}`, `${path}[${i}].k`);
      }
    }
    return parts;
  }

  readTail(v: unknown, path: string): IrElseTail | undefined {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'else tail must be an object', path);
      return undefined;
    }
    const t = m.get('t');
    if (t === 'inline') {
      const sev = m.get('severity');
      if (typeof sev !== 'string' || !SEVERITIES.has(sev)) {
        this.err('E1001', `invalid severity: ${String(sev)}`, `${path}.severity`);
        return undefined;
      }
      return {
        t: 'inline',
        severity: sev as IrSeverity,
        template: this.readTemplate(m.get('template'), `${path}.template`),
      };
    }
    if (t === 'ref') {
      const name = m.get('name');
      const args = m.get('args');
      if (!isNonEmptyStr(name) || !Array.isArray(args)) {
        this.err('E1001', 'ref tail requires name and args array', path);
        return undefined;
      }
      const outArgs: IrExpr[] = [];
      for (let i = 0; i < args.length; i++) {
        const ax = this.readExpr(args[i], `${path}.args[${i}]`);
        if (ax) outArgs.push(ax);
      }
      return { t: 'ref', name, args: outArgs };
    }
    this.err('E1001', `unknown tail kind: ${String(t)}`, `${path}.t`);
    return undefined;
  }

  readAnns(v: unknown, path: string): IrAnnotation[] {
    if (!Array.isArray(v)) {
      this.err('E1001', 'annotations must be an array', path);
      return [];
    }
    const out: IrAnnotation[] = [];
    for (let i = 0; i < v.length; i++) {
      const m = rawFieldMap(v[i]);
      if (!m) {
        this.err('E1001', 'annotation must be an object', `${path}[${i}]`);
        continue;
      }
      const name = m.get('name');
      const args = m.get('args');
      if (!isNonEmptyStr(name) || !Array.isArray(args)) {
        this.err('E1001', 'annotation requires name and args array', `${path}[${i}]`);
        continue;
      }
      const outArgs: IrExpr[] = [];
      for (let j = 0; j < args.length; j++) {
        const ax = this.readExpr(args[j], `${path}[${i}].args[${j}]`);
        if (ax) outArgs.push(ax);
      }
      const ann: IrAnnotation = { name, args: outArgs };
      if (m.has('origin') && m.get('origin') !== undefined) {
        const orig = this.readOrigin(m.get('origin'), `${path}[${i}].origin`);
        if (orig) ann.origin = orig;
      }
      out.push(ann);
    }
    return out;
  }

  readClauses(v: unknown, path: string): IrForClause[] {
    if (!Array.isArray(v)) {
      this.err('E1001', 'clauses must be an array', path);
      return [];
    }
    const out: IrForClause[] = [];
    for (let i = 0; i < v.length; i++) {
      const m = rawFieldMap(v[i]);
      if (!m) {
        this.err('E1001', 'for clause must be an object', `${path}[${i}]`);
        continue;
      }
      const varName = m.get('v');
      if (!isNonEmptyStr(varName))
        this.err('E1001', 'clause variable must be non-empty string', `${path}[${i}].v`);
      const iter = this.readExpr(m.get('iter'), `${path}[${i}].iter`);
      const rawFilters = m.get('filters');
      if (!Array.isArray(rawFilters)) {
        this.err('E1001', 'clause filters must be an array', `${path}[${i}].filters`);
        continue;
      }
      const filters: IrExpr[] = [];
      for (let j = 0; j < rawFilters.length; j++) {
        const fx = this.readExpr(rawFilters[j], `${path}[${i}].filters[${j}]`);
        if (fx) filters.push(fx);
      }
      if (isNonEmptyStr(varName) && iter) out.push({ v: varName, iter, filters });
    }
    return out;
  }

  readExpr(v: unknown, path: string): IrExpr | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'expression must be an object', path);
      return null;
    }
    const kind = m.get('e');
    switch (kind) {
      case 'lit': {
        const value = this.readScalar(m.get('value'), `${path}.value`);
        return value ? { e: 'lit', value } : null;
      }
      case 'quantity': {
        const num = m.get('num');
        const unit = m.get('unit');
        if (typeof num !== 'string' || !NUM_LEX_RE.test(num) || !Number.isFinite(Number(num))) {
          this.err('E1001', `invalid quantity numeric literal: ${String(num)}`, `${path}.num`);
          return null;
        }
        if (!isNonEmptyStr(unit)) {
          this.err('E1001', 'quantity unit must be non-empty string', `${path}.unit`);
          return null;
        }
        return { e: 'quantity', num, unit };
      }
      case 'template':
        return { e: 'template', parts: this.readTemplate(m.get('parts'), `${path}.parts`) };
      case 'name': {
        const name = m.get('name');
        if (!isNonEmptyStr(name)) {
          this.err('E1001', 'name expression requires non-empty name', `${path}.name`);
          return null;
        }
        return { e: 'name', name };
      }
      case 'ctx': {
        const name = m.get('name');
        if (typeof name !== 'string' || !CTX_NAMES.has(name)) {
          this.err('E1001', `invalid context variable: ${String(name)}`, `${path}.name`);
          return null;
        }
        return { e: 'ctx', name: name as '$this' | '$parent' | '$root' | '$key' | '$path' };
      }
      case 'referrers': {
        const type = m.get('type');
        const member = m.get('member');
        if (!isNonEmptyStr(type) || !isNonEmptyStr(member)) {
          this.err('E1001', 'referrers requires type and member', path);
          return null;
        }
        return { e: 'referrers', type, member };
      }
      case 'obj': {
        const raw = m.get('entries');
        if (!Array.isArray(raw)) {
          this.err('E1001', 'obj entries must be an array', `${path}.entries`);
          return null;
        }
        const entries: IrObjEntry[] = [];
        for (let i = 0; i < raw.length; i++) {
          const em = rawFieldMap(raw[i]);
          if (!em) {
            this.err('E1001', 'obj entry must be an object', `${path}.entries[${i}]`);
            continue;
          }
          const ek = em.get('kind');
          if (ek === 'kv') {
            const key = em.get('key');
            if (typeof key !== 'string')
              this.err('E1001', 'kv key must be string', `${path}.entries[${i}].key`);
            const val = this.readExpr(em.get('val'), `${path}.entries[${i}].val`);
            if (typeof key === 'string' && val) entries.push({ kind: 'kv', key, val });
          } else if (ek === 'spread') {
            const expr = this.readExpr(em.get('expr'), `${path}.entries[${i}].expr`);
            if (expr) entries.push({ kind: 'spread', expr });
          } else {
            this.err(
              'E1001',
              `unknown obj entry kind: ${String(ek)}`,
              `${path}.entries[${i}].kind`,
            );
          }
        }
        return { e: 'obj', entries };
      }
      case 'arr': {
        const raw = m.get('items');
        if (!Array.isArray(raw)) {
          this.err('E1001', 'arr items must be an array', `${path}.items`);
          return null;
        }
        const items: IrArrItem[] = [];
        for (let i = 0; i < raw.length; i++) {
          const im = rawFieldMap(raw[i]);
          if (!im) {
            this.err('E1001', 'arr item must be an object', `${path}.items[${i}]`);
            continue;
          }
          const spread = im.get('spread');
          if (typeof spread !== 'boolean')
            this.err('E1001', 'arr item spread must be boolean', `${path}.items[${i}].spread`);
          const expr = this.readExpr(im.get('expr'), `${path}.items[${i}].expr`);
          if (typeof spread === 'boolean' && expr) items.push({ spread, expr });
        }
        return { e: 'arr', items };
      }
      case 'comp': {
        const head = this.readExpr(m.get('head'), `${path}.head`);
        const clauses = this.readClauses(m.get('clauses'), `${path}.clauses`);
        return head ? { e: 'comp', head, clauses } : null;
      }
      case 'mapcomp': {
        const key = this.readExpr(m.get('key'), `${path}.key`);
        const val = this.readExpr(m.get('val'), `${path}.val`);
        const clauses = this.readClauses(m.get('clauses'), `${path}.clauses`);
        return key && val ? { e: 'mapcomp', key, val, clauses } : null;
      }
      case 'bin': {
        const op = m.get('op');
        if (!isNonEmptyStr(op)) this.err('E1001', 'bin op must be non-empty string', `${path}.op`);
        const l = this.readExpr(m.get('l'), `${path}.l`);
        const r = this.readExpr(m.get('r'), `${path}.r`);
        return isNonEmptyStr(op) && l && r ? { e: 'bin', op, l, r } : null;
      }
      case 'un': {
        const op = m.get('op');
        if (!isNonEmptyStr(op)) this.err('E1001', 'un op must be non-empty string', `${path}.op`);
        const x = this.readExpr(m.get('x'), `${path}.x`);
        return isNonEmptyStr(op) && x ? { e: 'un', op, x } : null;
      }
      case 'if': {
        const c = this.readExpr(m.get('c'), `${path}.c`);
        const t = this.readExpr(m.get('t'), `${path}.t`);
        const f = this.readExpr(m.get('f'), `${path}.f`);
        return c && t && f ? { e: 'if', c, t, f } : null;
      }
      case 'lambda': {
        const params = m.get('params');
        if (!Array.isArray(params) || !params.every(isNonEmptyStr)) {
          this.err('E1001', 'lambda params must be non-empty strings', `${path}.params`);
          return null;
        }
        const body = this.readExpr(m.get('body'), `${path}.body`);
        return body ? { e: 'lambda', params: [...params], body } : null;
      }
      case 'call': {
        const fn = this.readExpr(m.get('fn'), `${path}.fn`);
        const rawArgs = m.get('args');
        if (!Array.isArray(rawArgs)) {
          this.err('E1001', 'call args must be an array', `${path}.args`);
          return null;
        }
        const args: IrExpr[] = [];
        for (let i = 0; i < rawArgs.length; i++) {
          const ax = this.readExpr(rawArgs[i], `${path}.args[${i}]`);
          if (ax) args.push(ax);
        }
        return fn ? { e: 'call', fn, args } : null;
      }
      case 'member': {
        const x = this.readExpr(m.get('x'), `${path}.x`);
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'member access requires non-empty name', `${path}.name`);
        const safe = m.get('safe');
        if (safe !== undefined && typeof safe !== 'boolean') {
          this.err('E1001', 'member safe must be boolean', `${path}.safe`);
        }
        if (!x || !isNonEmptyStr(name)) return null;
        return safe ? { e: 'member', x, name, safe: true } : { e: 'member', x, name };
      }
      case 'index': {
        const x = this.readExpr(m.get('x'), `${path}.x`);
        const i = this.readExpr(m.get('i'), `${path}.i`);
        return x && i ? { e: 'index', x, i } : null;
      }
      case 'with': {
        const base = this.readExpr(m.get('base'), `${path}.base`);
        const patch = this.readExpr(m.get('patch'), `${path}.patch`);
        return base && patch ? { e: 'with', base, patch } : null;
      }
      case 'pattern': {
        const re = m.get('re');
        if (typeof re !== 'string') {
          this.err('E1001', 'pattern re must be string', `${path}.re`);
          return null;
        }
        return { e: 'pattern', re };
      }
      case 'match': {
        const subject = this.readExpr(m.get('subject'), `${path}.subject`);
        const rawArms = m.get('arms');
        if (!Array.isArray(rawArms)) {
          this.err('E1001', 'match arms must be an array', `${path}.arms`);
          return null;
        }
        const arms: IrMatchArm[] = [];
        for (let i = 0; i < rawArms.length; i++) {
          const am = rawFieldMap(rawArms[i]);
          if (!am) {
            this.err('E1001', 'match arm must be an object', `${path}.arms[${i}]`);
            continue;
          }
          const av = am.get('v');
          if (!isNonEmptyStr(av))
            this.err(
              'E1001',
              'match arm variable must be non-empty string',
              `${path}.arms[${i}].v`,
            );
          const type =
            am.has('type') && am.get('type') !== undefined
              ? (this.readType(am.get('type'), `${path}.arms[${i}].type`) ?? undefined)
              : undefined;
          const body = this.readExpr(am.get('body'), `${path}.arms[${i}].body`);
          if (isNonEmptyStr(av) && body) arms.push({ v: av, ...(type ? { type } : {}), body });
        }
        return subject ? { e: 'match', subject, arms } : null;
      }
      default:
        this.err('E1001', `unknown expression kind: ${String(kind)}`, `${path}.e`);
        return null;
    }
  }

  readMember(v: unknown, path: string): IrMember | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'member must be an object', path);
      return null;
    }
    const kind = m.get('m');
    let out: IrMember | null = null;
    switch (kind) {
      case 'required':
      case 'optional': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'member name must be non-empty string', `${path}.name`);
        const type = this.readType(m.get('type'), `${path}.type`);
        if (isNonEmptyStr(name) && type) out = { m: kind, name, type };
        break;
      }
      case 'defaulted': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'member name must be non-empty string', `${path}.name`);
        const type = this.readType(m.get('type'), `${path}.type`);
        const expr = this.readExpr(m.get('expr'), `${path}.expr`);
        if (isNonEmptyStr(name) && type && expr) out = { m: 'defaulted', name, type, expr };
        break;
      }
      case 'derived':
      case 'hidden': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'member name must be non-empty string', `${path}.name`);
        const type =
          m.has('type') && m.get('type') !== undefined
            ? (this.readType(m.get('type'), `${path}.type`) ?? undefined)
            : undefined;
        const expr = this.readExpr(m.get('expr'), `${path}.expr`);
        if (isNonEmptyStr(name) && expr) {
          out = { m: kind, name, ...(type ? { type } : {}), expr };
        }
        break;
      }
      case 'context': {
        const variable = m.get('variable');
        if (typeof variable !== 'string' || !DECL_CTX_VARS.has(variable)) {
          this.err(
            'E1001',
            `invalid context declaration variable: ${String(variable)}`,
            `${path}.variable`,
          );
        }
        const type = this.readType(m.get('type'), `${path}.type`);
        if (typeof variable === 'string' && DECL_CTX_VARS.has(variable) && type) {
          out = { m: 'context', variable: variable as '$parent' | '$root' | '$key', type };
        }
        break;
      }
      case 'assert': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'assert name must be non-empty string', `${path}.name`);
        const cond = this.readExpr(m.get('cond'), `${path}.cond`);
        const tail =
          m.has('tail') && m.get('tail') !== undefined
            ? this.readTail(m.get('tail'), `${path}.tail`)
            : undefined;
        if (isNonEmptyStr(name) && cond) {
          out = { m: 'assert', name, cond, ...(tail ? { tail } : {}) };
        }
        break;
      }
      case 'when': {
        const cond = this.readExpr(m.get('cond'), `${path}.cond`);
        const rawBody = m.get('body');
        if (!Array.isArray(rawBody)) {
          this.err('E1001', 'when body must be an array', `${path}.body`);
          return null;
        }
        const body: IrMember[] = [];
        for (let i = 0; i < rawBody.length; i++) {
          const bm = this.readMember(rawBody[i], `${path}.body[${i}]`);
          if (bm) body.push(bm);
        }
        if (cond) out = { m: 'when', cond, body };
        break;
      }
      default:
        this.err('E1001', `unknown member kind: ${String(kind)}`, `${path}.m`);
        return null;
    }
    if (out && m.has('annotations') && m.get('annotations') !== undefined) {
      const anns = this.readAnns(m.get('annotations'), `${path}.annotations`);
      if (anns.length) out.annotations = anns;
    }
    if (out && m.has('origin') && m.get('origin') !== undefined) {
      const orig = this.readOrigin(m.get('origin'), `${path}.origin`);
      if (orig) out.origin = orig;
    }
    return out;
  }

  readType(v: unknown, path: string): IrType | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'type must be an object', path);
      return null;
    }
    const kind = m.get('k');
    switch (kind) {
      case 'prim': {
        const name = m.get('name');
        if (typeof name !== 'string' || !PRIM_NAMES.has(name)) {
          this.err('E1001', `unknown primitive type: ${String(name)}`, `${path}.name`);
          return null;
        }
        return { k: 'prim', name: name as 'int' | 'uint' | 'float' | 'bool' | 'string' | 'null' };
      }
      case 'lit': {
        const value = this.readScalar(m.get('value'), `${path}.value`);
        return value ? { k: 'lit', value } : null;
      }
      case 'range': {
        const lo = this.readBound(m.get('lo'), `${path}.lo`);
        const hi = this.readBound(m.get('hi'), `${path}.hi`);
        const excl = m.get('excl');
        if (typeof excl !== 'boolean')
          this.err('E1001', 'range excl must be boolean', `${path}.excl`);
        return lo && hi && typeof excl === 'boolean' ? { k: 'range', lo, hi, excl } : null;
      }
      case 'pattern': {
        const re = m.get('re');
        if (typeof re !== 'string') {
          this.err('E1001', 'pattern type requires string re', `${path}.re`);
          return null;
        }
        return { k: 'pattern', re };
      }
      case 'record': {
        const rawMembers = m.get('members');
        const open = m.get('open');
        if (!Array.isArray(rawMembers) || typeof open !== 'boolean') {
          this.err('E1001', 'record type requires members array and boolean open', path);
          return null;
        }
        const members: IrMember[] = [];
        for (let i = 0; i < rawMembers.length; i++) {
          const mem = this.readMember(rawMembers[i], `${path}.members[${i}]`);
          if (mem) members.push(mem);
        }
        return { k: 'record', members, open };
      }
      case 'map': {
        const key = this.readType(m.get('key'), `${path}.key`);
        const val = this.readType(m.get('val'), `${path}.val`);
        return key && val ? { k: 'map', key, val } : null;
      }
      case 'array': {
        const elem = this.readType(m.get('elem'), `${path}.elem`);
        const lo =
          m.has('lo') && m.get('lo') !== undefined
            ? (this.readBound(m.get('lo'), `${path}.lo`) ?? undefined)
            : undefined;
        const hi =
          m.has('hi') && m.get('hi') !== undefined
            ? (this.readBound(m.get('hi'), `${path}.hi`) ?? undefined)
            : undefined;
        const excl = m.get('excl');
        if (excl !== undefined && typeof excl !== 'boolean') {
          this.err('E1001', 'array excl must be boolean', `${path}.excl`);
        }
        if (!elem) return null;
        const out: IrType = { k: 'array', elem };
        if (lo) out.lo = lo;
        if (hi) out.hi = hi;
        if (excl) out.excl = true;
        return out;
      }
      case 'union':
      case 'isect': {
        const rawArms = m.get('arms');
        if (!Array.isArray(rawArms)) {
          this.err('E1001', `${kind} arms must be an array`, `${path}.arms`);
          return null;
        }
        const arms: IrType[] = [];
        for (let i = 0; i < rawArms.length; i++) {
          const a = this.readType(rawArms[i], `${path}.arms[${i}]`);
          if (a) arms.push(a);
        }
        return { k: kind, arms };
      }
      case 'func': {
        const rawParams = m.get('params');
        if (!Array.isArray(rawParams)) {
          this.err('E1001', 'func params must be an array', `${path}.params`);
          return null;
        }
        const params: IrType[] = [];
        for (let i = 0; i < rawParams.length; i++) {
          const p = this.readType(rawParams[i], `${path}.params[${i}]`);
          if (p) params.push(p);
        }
        const ret = this.readType(m.get('ret'), `${path}.ret`);
        return ret ? { k: 'func', params, ret } : null;
      }
      case 'named': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'named type requires non-empty name', `${path}.name`);
        const rawArgs = m.get('args');
        const args: IrType[] = [];
        if (rawArgs !== undefined) {
          if (!Array.isArray(rawArgs))
            this.err('E1001', 'named args must be an array', `${path}.args`);
          else {
            for (let i = 0; i < rawArgs.length; i++) {
              const a = this.readType(rawArgs[i], `${path}.args[${i}]`);
              if (a) args.push(a);
            }
          }
        }
        let preds: IrExpr[] | undefined;
        if (m.has('preds') && m.get('preds') !== undefined) {
          const rawPreds = m.get('preds');
          if (!Array.isArray(rawPreds))
            this.err('E1001', 'named preds must be an array', `${path}.preds`);
          else {
            preds = [];
            for (let i = 0; i < rawPreds.length; i++) {
              const px = this.readExpr(rawPreds[i], `${path}.preds[${i}]`);
              if (px) preds.push(px);
            }
          }
        }
        const ext =
          m.has('ext') && m.get('ext') !== undefined
            ? (this.readType(m.get('ext'), `${path}.ext`) ?? undefined)
            : undefined;
        if (!isNonEmptyStr(name)) return null;
        const out: IrType = { k: 'named', name, args };
        if (preds?.length) out.preds = preds;
        if (ext) out.ext = ext;
        return out;
      }
      default:
        this.err('E1001', `unknown type kind: ${String(kind)}`, `${path}.k`);
        return null;
    }
  }

  readImportItems(v: unknown, path: string): IrImportItem[] {
    if (!Array.isArray(v)) {
      this.err('E1001', 'import items must be an array', path);
      return [];
    }
    const items: IrImportItem[] = [];
    for (let i = 0; i < v.length; i++) {
      const m = rawFieldMap(v[i]);
      if (!m) {
        this.err('E1001', 'import item must be an object', `${path}[${i}]`);
        continue;
      }
      const name = m.get('name');
      const alias = m.get('as');
      if (!isNonEmptyStr(name)) {
        this.err('E1001', 'import item name must be non-empty string', `${path}[${i}].name`);
        continue;
      }
      if (alias !== undefined && !isNonEmptyStr(alias)) {
        this.err('E1001', 'import alias must be non-empty string', `${path}[${i}].as`);
        continue;
      }
      items.push(alias ? { name, as: alias } : { name });
    }
    return items;
  }

  readDecl(v: unknown, path: string): IrDecl | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'declaration must be an object', path);
      return null;
    }
    const kind = m.get('d');
    let out: IrDecl | null = null;
    switch (kind) {
      case 'type': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'type name must be non-empty string', `${path}.name`);
        let params: { name: string; type?: IrType }[] | undefined;
        if (m.has('params') && m.get('params') !== undefined) {
          const rp = m.get('params');
          if (!Array.isArray(rp))
            this.err('E1001', 'type params must be an array', `${path}.params`);
          else {
            params = [];
            for (let i = 0; i < rp.length; i++) {
              const pm = rawFieldMap(rp[i]);
              if (!pm) {
                this.err('E1001', 'type param must be an object', `${path}.params[${i}]`);
                continue;
              }
              const pn = pm.get('name');
              if (!isNonEmptyStr(pn))
                this.err('E1001', 'type param name must be non-empty', `${path}.params[${i}].name`);
              const pt =
                pm.has('type') && pm.get('type') !== undefined
                  ? (this.readType(pm.get('type'), `${path}.params[${i}].type`) ?? undefined)
                  : undefined;
              if (isNonEmptyStr(pn)) params.push(pt ? { name: pn, type: pt } : { name: pn });
            }
          }
        }
        const type = this.readType(m.get('type'), `${path}.type`);
        const tail =
          m.has('tail') && m.get('tail') !== undefined
            ? this.readTail(m.get('tail'), `${path}.tail`)
            : undefined;
        if (isNonEmptyStr(name) && type) {
          out = {
            d: 'type',
            name,
            ...(params?.length ? { params } : {}),
            type,
            ...(tail ? { tail } : {}),
          };
        }
        break;
      }
      case 'const': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'const name must be non-empty string', `${path}.name`);
        const type =
          m.has('type') && m.get('type') !== undefined
            ? (this.readType(m.get('type'), `${path}.type`) ?? undefined)
            : undefined;
        const expr = this.readExpr(m.get('expr'), `${path}.expr`);
        if (isNonEmptyStr(name) && expr) {
          out = { d: 'const', name, ...(type ? { type } : {}), expr };
        }
        break;
      }
      case 'func': {
        const name = m.get('name');
        const rp = m.get('params');
        if (!isNonEmptyStr(name) || !Array.isArray(rp)) {
          this.err('E1001', 'func requires name and params array', path);
          return null;
        }
        const params: { name: string; type: IrType }[] = [];
        for (let i = 0; i < rp.length; i++) {
          const pm = rawFieldMap(rp[i]);
          if (!pm) {
            this.err('E1001', 'func param must be an object', `${path}.params[${i}]`);
            continue;
          }
          const pn = pm.get('name');
          const pt = this.readType(pm.get('type'), `${path}.params[${i}].type`);
          if (!isNonEmptyStr(pn))
            this.err('E1001', 'func param name must be non-empty', `${path}.params[${i}].name`);
          else if (pt) params.push({ name: pn, type: pt });
        }
        const ret =
          m.has('ret') && m.get('ret') !== undefined
            ? (this.readType(m.get('ret'), `${path}.ret`) ?? undefined)
            : undefined;
        const body = this.readExpr(m.get('body'), `${path}.body`);
        if (body) out = { d: 'func', name, params, ...(ret ? { ret } : {}), body };
        break;
      }
      case 'output': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'output name must be non-empty string', `${path}.name`);
        const type = this.readType(m.get('type'), `${path}.type`);
        const expr = this.readExpr(m.get('expr'), `${path}.expr`);
        if (isNonEmptyStr(name) && type && expr) out = { d: 'output', name, type, expr };
        break;
      }
      case 'input': {
        const name = m.get('name');
        if (!isNonEmptyStr(name))
          this.err('E1001', 'input name must be non-empty string', `${path}.name`);
        const type = this.readType(m.get('type'), `${path}.type`);
        const fallback =
          m.has('fallback') && m.get('fallback') !== undefined
            ? (this.readExpr(m.get('fallback'), `${path}.fallback`) ?? undefined)
            : undefined;
        if (isNonEmptyStr(name) && type) {
          out = { d: 'input', name, type, ...(fallback ? { fallback } : {}) };
        }
        break;
      }
      case 'diagnostic': {
        const name = m.get('name');
        const rp = m.get('params');
        const sev = m.get('severity');
        if (
          !isNonEmptyStr(name) ||
          !Array.isArray(rp) ||
          typeof sev !== 'string' ||
          !SEVERITIES.has(sev)
        ) {
          this.err('E1001', 'invalid diagnostic declaration', path);
          return null;
        }
        const params: { name: string; type: IrType }[] = [];
        for (let i = 0; i < rp.length; i++) {
          const pm = rawFieldMap(rp[i]);
          if (!pm) continue;
          const pn = pm.get('name');
          const pt = this.readType(pm.get('type'), `${path}.params[${i}].type`);
          if (isNonEmptyStr(pn) && pt) params.push({ name: pn, type: pt });
        }
        out = {
          d: 'diagnostic',
          name,
          params,
          severity: sev as IrSeverity,
          template: this.readTemplate(m.get('template'), `${path}.template`),
        };
        break;
      }
      case 'dimension': {
        const name = m.get('name');
        if (!isNonEmptyStr(name)) {
          this.err('E1001', 'dimension name must be non-empty', `${path}.name`);
          return null;
        }
        let terms: { name: string; exp: number }[] | undefined;
        if (m.has('terms') && m.get('terms') !== undefined) {
          const rt = m.get('terms');
          if (!Array.isArray(rt))
            this.err('E1001', 'dimension terms must be an array', `${path}.terms`);
          else {
            terms = [];
            for (let i = 0; i < rt.length; i++) {
              const tm = rawFieldMap(rt[i]);
              if (!tm) continue;
              const tn = tm.get('name');
              const exp = toNumInt(tm.get('exp'));
              if (!isNonEmptyStr(tn) || exp === null) {
                this.err(
                  'E1001',
                  'dimension term requires name and integer exp',
                  `${path}.terms[${i}]`,
                );
              } else {
                terms.push({ name: tn, exp });
              }
            }
          }
        }
        out = { d: 'dimension', name, ...(terms !== undefined ? { terms } : {}) };
        break;
      }
      case 'unit': {
        const name = m.get('name');
        if (!isNonEmptyStr(name)) {
          this.err('E1001', 'unit name must be non-empty', `${path}.name`);
          return null;
        }
        const dim = m.get('dim');
        const base = m.get('base');
        const factor =
          m.has('factor') && m.get('factor') !== undefined
            ? (this.readExpr(m.get('factor'), `${path}.factor`) ?? undefined)
            : undefined;
        if (dim !== undefined && !isNonEmptyStr(dim))
          this.err('E1001', 'unit dim must be non-empty string', `${path}.dim`);
        if (base !== undefined && !isNonEmptyStr(base))
          this.err('E1001', 'unit base must be non-empty string', `${path}.base`);
        out = {
          d: 'unit',
          name,
          ...(isNonEmptyStr(dim) ? { dim } : {}),
          ...(factor ? { factor } : {}),
          ...(isNonEmptyStr(base) ? { base } : {}),
        };
        break;
      }
      case 'import': {
        const from = m.get('from');
        if (!isNonEmptyStr(from)) {
          this.err('E1001', 'import from must be non-empty string', `${path}.from`);
          return null;
        }
        const ns = m.get('ns');
        const names =
          m.has('names') && m.get('names') !== undefined
            ? this.readImportItems(m.get('names'), `${path}.names`)
            : undefined;
        if (ns !== undefined && !isNonEmptyStr(ns))
          this.err('E1001', 'import ns must be non-empty string', `${path}.ns`);
        if (ns === undefined && names === undefined)
          this.err('E1001', 'import requires names or ns', path);
        out = {
          d: 'import',
          from,
          ...(names !== undefined ? { names } : {}),
          ...(isNonEmptyStr(ns) ? { ns } : {}),
        };
        break;
      }
      case 're_export': {
        const from = m.get('from');
        if (!isNonEmptyStr(from)) {
          this.err('E1001', 're_export from must be non-empty string', `${path}.from`);
          return null;
        }
        const names = this.readImportItems(m.get('names'), `${path}.names`);
        out = { d: 're_export', from, names };
        break;
      }
      default:
        this.err('E1001', `unknown declaration kind: ${String(kind)}`, `${path}.d`);
        return null;
    }
    if (out) {
      if (m.has('exported') && m.get('exported') !== undefined) {
        const exp = m.get('exported');
        if (typeof exp !== 'boolean')
          this.err('E1001', 'exported must be boolean', `${path}.exported`);
        else if (exp) out.exported = true;
      }
      if (m.has('annotations') && m.get('annotations') !== undefined) {
        const anns = this.readAnns(m.get('annotations'), `${path}.annotations`);
        if (anns.length) out.annotations = anns;
      }
      if (m.has('origin') && m.get('origin') !== undefined) {
        const orig = this.readOrigin(m.get('origin'), `${path}.origin`);
        if (orig) out.origin = orig;
      }
    }
    return out;
  }

  readEnvelope(v: unknown): IrEnvelope | null {
    const m = rawFieldMap(v);
    if (!m) {
      this.err('E1001', 'IR root must be an object', '$');
      return null;
    }
    const ver = m.get('ir_version');
    if (typeof ver !== 'string') {
      this.err('E1001', 'missing ir_version string', '$.ir_version');
    } else if (ver !== IR_VERSION) {
      this.err(
        'E1002',
        `unsupported IR version "${ver}" (expected "${IR_VERSION}")`,
        '$.ir_version',
      );
    }
    const entry = m.get('entry');
    if (!isNonEmptyStr(entry)) {
      this.err('E1001', 'entry must be a non-empty string', '$.entry');
    }
    const rawMods = m.get('modules');
    if (!Array.isArray(rawMods) || rawMods.length === 0) {
      this.err('E1001', 'modules must be a non-empty array', '$.modules');
    }
    const rawExts = m.get('extensions');
    const extensions: string[] = [];
    if (rawExts !== undefined) {
      if (!Array.isArray(rawExts)) this.err('E1001', 'extensions must be an array', '$.extensions');
      else {
        for (let i = 0; i < rawExts.length; i++) {
          if (!isNonEmptyStr(rawExts[i])) {
            this.err(
              'E1001',
              'extension identifier must be non-empty string',
              `$.extensions[${i}]`,
            );
          } else {
            extensions.push(rawExts[i] as string);
          }
        }
      }
    }
    const modules: IrModule[] = [];
    const ids = new Set<string>();
    if (Array.isArray(rawMods)) {
      for (let i = 0; i < rawMods.length; i++) {
        const mp = `$.modules[${i}]`;
        const mm = rawFieldMap(rawMods[i]);
        if (!mm) {
          this.err('E1001', 'module must be an object', mp);
          continue;
        }
        const id = mm.get('id');
        if (!isNonEmptyStr(id)) {
          this.err('E1001', 'module id must be non-empty string', `${mp}.id`);
          continue;
        }
        if (ids.has(id)) {
          this.err('E1001', `duplicate module id "${id}"`, `${mp}.id`);
          continue;
        }
        ids.add(id);
        const rawDecls = mm.get('declarations');
        if (!Array.isArray(rawDecls)) {
          this.err('E1001', 'module declarations must be an array', `${mp}.declarations`);
          continue;
        }
        const declarations: IrDecl[] = [];
        for (let j = 0; j < rawDecls.length; j++) {
          const decl = this.readDecl(rawDecls[j], `${mp}.declarations[${j}]`);
          if (decl) declarations.push(decl);
        }
        const mod: IrModule = { id, declarations };
        if (mm.has('origin') && mm.get('origin') !== undefined) {
          const orig = this.readOrigin(mm.get('origin'), `${mp}.origin`);
          if (orig) mod.origin = orig;
        }
        modules.push(mod);
      }
    }
    if (isNonEmptyStr(entry) && modules.length > 0 && !ids.has(entry)) {
      this.err('E1001', `entry module "${entry}" not found in modules`, '$.entry');
    }
    for (let i = 0; i < modules.length; i++) {
      const mod = modules[i];
      for (let j = 0; j < mod.declarations.length; j++) {
        const d = mod.declarations[j];
        if ((d.d === 'import' || d.d === 're_export') && !ids.has(d.from)) {
          this.err(
            'E1001',
            `module "${mod.id}" references unknown module "${d.from}"`,
            `$.modules[${i}].declarations[${j}].from`,
          );
        }
      }
    }
    if (this.diags.length > 0 || !isNonEmptyStr(entry)) return null;
    return { ir_version: IR_VERSION, entry, modules, extensions };
  }
}

/** Validate an in-memory `IrEnvelope`, returning structural/version diagnostics (`E1001`/`E1002`). */
export function validateIrEnvelope(envelope: unknown, file = '<ir>'): CoreDiagnostic[] {
  const dec = new IrDecoder(file);
  dec.readEnvelope(envelope);
  return dec.diags;
}

/** Parse and validate `decl-ir/v1` wire JSON losslessly, failing closed on invalid input. */
export function parseIr(jsonText: string, file = '<ir>'): IrParseResult {
  try {
    JSON.parse(jsonText);
  } catch (err: any) {
    return {
      ok: false,
      diagnostics: [
        makeCoreDiagnostic(file, 'error', `invalid IR JSON: ${err?.message ?? String(err)}`, '$', {
          code: 'E1001',
        }),
      ],
    };
  }
  let raw: unknown;
  try {
    raw = readJson(jsonText);
  } catch (err: any) {
    return {
      ok: false,
      diagnostics: [
        makeCoreDiagnostic(file, 'error', `invalid IR JSON: ${err?.message ?? String(err)}`, '$', {
          code: 'E1001',
        }),
      ],
    };
  }
  const dec = new IrDecoder(file);
  const envelope = dec.readEnvelope(raw);
  if (dec.diags.length || !envelope) return { ok: false, diagnostics: dec.diags };
  return { ok: true, envelope, diagnostics: [] };
}

// ---------------- canonical single-line IR serialization ----------------

function encOrigin(o: IrOrigin): string {
  const parts = [`"source":${JSON.stringify(o.source)}`];
  if (o.line !== undefined) parts.push(`"line":${o.line}`);
  if (o.col !== undefined) parts.push(`"col":${o.col}`);
  if (o.end_line !== undefined) parts.push(`"end_line":${o.end_line}`);
  if (o.end_col !== undefined) parts.push(`"end_col":${o.end_col}`);
  return `{${parts.join(',')}}`;
}

function encScalar(s: IrScalar): string {
  switch (s.k) {
    case 'null':
      return '{"k":"null"}';
    case 'bool':
      return `{"k":"bool","v":${s.v}}`;
    case 'int':
    case 'float':
    case 'string':
      return `{"k":${JSON.stringify(s.k)},"v":${JSON.stringify(s.v)}}`;
  }
}

function encBound(b: IrBound): string {
  if (b.k === 'const') return `{"k":"const","name":${JSON.stringify(b.name)}}`;
  return `{"k":${JSON.stringify(b.k)},"v":${JSON.stringify(b.v)}}`;
}

function encTemplate(parts: IrTemplatePart[]): string {
  return `[${parts
    .map((p) =>
      p.k === 'text'
        ? `{"k":"text","v":${JSON.stringify(p.v)}}`
        : `{"k":"expr","expr":${encExpr(p.expr)}}`,
    )
    .join(',')}]`;
}

function encTail(t: IrElseTail): string {
  if (t.t === 'inline') {
    return `{"t":"inline","severity":${JSON.stringify(t.severity)},"template":${encTemplate(t.template)}}`;
  }
  return `{"t":"ref","name":${JSON.stringify(t.name)},"args":[${t.args.map(encExpr).join(',')}]}`;
}

function encAnns(anns: IrAnnotation[]): string {
  return `[${anns
    .map((a) => {
      const p = [`"name":${JSON.stringify(a.name)}`, `"args":[${a.args.map(encExpr).join(',')}]`];
      if (a.origin) p.push(`"origin":${encOrigin(a.origin)}`);
      return `{${p.join(',')}}`;
    })
    .join(',')}]`;
}

function encClauses(cs: IrForClause[]): string {
  return `[${cs
    .map(
      (c) =>
        `{"v":${JSON.stringify(c.v)},"iter":${encExpr(c.iter)},"filters":[${c.filters.map(encExpr).join(',')}]}`,
    )
    .join(',')}]`;
}

function encExpr(x: IrExpr): string {
  switch (x.e) {
    case 'lit':
      return `{"e":"lit","value":${encScalar(x.value)}}`;
    case 'quantity':
      return `{"e":"quantity","num":${JSON.stringify(x.num)},"unit":${JSON.stringify(x.unit)}}`;
    case 'template':
      return `{"e":"template","parts":${encTemplate(x.parts)}}`;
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
            ? `{"kind":"spread","expr":${encExpr(en.expr)}}`
            : `{"kind":"kv","key":${JSON.stringify(en.key)},"val":${encExpr(en.val)}}`,
        )
        .join(',')}]}`;
    case 'arr':
      return `{"e":"arr","items":[${x.items
        .map((it) => `{"spread":${it.spread},"expr":${encExpr(it.expr)}}`)
        .join(',')}]}`;
    case 'comp':
      return `{"e":"comp","head":${encExpr(x.head)},"clauses":${encClauses(x.clauses)}}`;
    case 'mapcomp':
      return `{"e":"mapcomp","key":${encExpr(x.key)},"val":${encExpr(x.val)},"clauses":${encClauses(x.clauses)}}`;
    case 'bin':
      return `{"e":"bin","op":${JSON.stringify(x.op)},"l":${encExpr(x.l)},"r":${encExpr(x.r)}}`;
    case 'un':
      return `{"e":"un","op":${JSON.stringify(x.op)},"x":${encExpr(x.x)}}`;
    case 'if':
      return `{"e":"if","c":${encExpr(x.c)},"t":${encExpr(x.t)},"f":${encExpr(x.f)}}`;
    case 'lambda':
      return `{"e":"lambda","params":[${x.params.map((p) => JSON.stringify(p)).join(',')}],"body":${encExpr(x.body)}}`;
    case 'call':
      return `{"e":"call","fn":${encExpr(x.fn)},"args":[${x.args.map(encExpr).join(',')}]}`;
    case 'member': {
      const p = [`"e":"member"`, `"x":${encExpr(x.x)}`, `"name":${JSON.stringify(x.name)}`];
      if (x.safe) p.push(`"safe":true`);
      return `{${p.join(',')}}`;
    }
    case 'index':
      return `{"e":"index","x":${encExpr(x.x)},"i":${encExpr(x.i)}}`;
    case 'with':
      return `{"e":"with","base":${encExpr(x.base)},"patch":${encExpr(x.patch)}}`;
    case 'pattern':
      return `{"e":"pattern","re":${JSON.stringify(x.re)}}`;
    case 'match':
      return `{"e":"match","subject":${encExpr(x.subject)},"arms":[${x.arms
        .map((a) => {
          const p = [`"v":${JSON.stringify(a.v)}`];
          if (a.type) p.push(`"type":${encType(a.type)}`);
          p.push(`"body":${encExpr(a.body)}`);
          return `{${p.join(',')}}`;
        })
        .join(',')}]}`;
  }
}

function encMember(m: IrMember): string {
  const p: string[] = [`"m":${JSON.stringify(m.m)}`];
  switch (m.m) {
    case 'required':
    case 'optional':
      p.push(`"name":${JSON.stringify(m.name)}`, `"type":${encType(m.type)}`);
      break;
    case 'defaulted':
      p.push(
        `"name":${JSON.stringify(m.name)}`,
        `"type":${encType(m.type)}`,
        `"expr":${encExpr(m.expr)}`,
      );
      break;
    case 'derived':
    case 'hidden':
      p.push(`"name":${JSON.stringify(m.name)}`);
      if (m.type) p.push(`"type":${encType(m.type)}`);
      p.push(`"expr":${encExpr(m.expr)}`);
      break;
    case 'context':
      p.push(`"variable":${JSON.stringify(m.variable)}`, `"type":${encType(m.type)}`);
      break;
    case 'assert':
      p.push(`"name":${JSON.stringify(m.name)}`, `"cond":${encExpr(m.cond)}`);
      if (m.tail) p.push(`"tail":${encTail(m.tail)}`);
      break;
    case 'when':
      p.push(`"cond":${encExpr(m.cond)}`, `"body":[${m.body.map(encMember).join(',')}]`);
      break;
  }
  if (m.annotations?.length) p.push(`"annotations":${encAnns(m.annotations)}`);
  if (m.origin) p.push(`"origin":${encOrigin(m.origin)}`);
  return `{${p.join(',')}}`;
}

function encType(t: IrType): string {
  switch (t.k) {
    case 'prim':
      return `{"k":"prim","name":${JSON.stringify(t.name)}}`;
    case 'lit':
      return `{"k":"lit","value":${encScalar(t.value)}}`;
    case 'range':
      return `{"k":"range","lo":${encBound(t.lo)},"hi":${encBound(t.hi)},"excl":${t.excl}}`;
    case 'pattern':
      return `{"k":"pattern","re":${JSON.stringify(t.re)}}`;
    case 'record':
      return `{"k":"record","members":[${t.members.map(encMember).join(',')}],"open":${t.open}}`;
    case 'map':
      return `{"k":"map","key":${encType(t.key)},"val":${encType(t.val)}}`;
    case 'array': {
      const p = [`"k":"array"`, `"elem":${encType(t.elem)}`];
      if (t.lo) p.push(`"lo":${encBound(t.lo)}`);
      if (t.hi) p.push(`"hi":${encBound(t.hi)}`);
      if (t.excl) p.push(`"excl":true`);
      return `{${p.join(',')}}`;
    }
    case 'union':
    case 'isect':
      return `{"k":${JSON.stringify(t.k)},"arms":[${t.arms.map(encType).join(',')}]}`;
    case 'func':
      return `{"k":"func","params":[${t.params.map(encType).join(',')}],"ret":${encType(t.ret)}}`;
    case 'named': {
      const p = [
        `"k":"named"`,
        `"name":${JSON.stringify(t.name)}`,
        `"args":[${t.args.map(encType).join(',')}]`,
      ];
      if (t.preds?.length) p.push(`"preds":[${t.preds.map(encExpr).join(',')}]`);
      if (t.ext) p.push(`"ext":${encType(t.ext)}`);
      return `{${p.join(',')}}`;
    }
  }
}

function encImportItems(items: IrImportItem[]): string {
  return `[${items
    .map((it) =>
      it.as
        ? `{"name":${JSON.stringify(it.name)},"as":${JSON.stringify(it.as)}}`
        : `{"name":${JSON.stringify(it.name)}}`,
    )
    .join(',')}]`;
}

function encDecl(d: IrDecl): string {
  const p: string[] = [`"d":${JSON.stringify(d.d)}`];
  switch (d.d) {
    case 'type':
      p.push(`"name":${JSON.stringify(d.name)}`);
      if (d.params?.length) {
        p.push(
          `"params":[${d.params
            .map((tp) =>
              tp.type
                ? `{"name":${JSON.stringify(tp.name)},"type":${encType(tp.type)}}`
                : `{"name":${JSON.stringify(tp.name)}}`,
            )
            .join(',')}]`,
        );
      }
      p.push(`"type":${encType(d.type)}`);
      if (d.tail) p.push(`"tail":${encTail(d.tail)}`);
      break;
    case 'const':
      p.push(`"name":${JSON.stringify(d.name)}`);
      if (d.type) p.push(`"type":${encType(d.type)}`);
      p.push(`"expr":${encExpr(d.expr)}`);
      break;
    case 'func':
      p.push(
        `"name":${JSON.stringify(d.name)}`,
        `"params":[${d.params
          .map((fp) => `{"name":${JSON.stringify(fp.name)},"type":${encType(fp.type)}}`)
          .join(',')}]`,
      );
      if (d.ret) p.push(`"ret":${encType(d.ret)}`);
      p.push(`"body":${encExpr(d.body)}`);
      break;
    case 'output':
      p.push(
        `"name":${JSON.stringify(d.name)}`,
        `"type":${encType(d.type)}`,
        `"expr":${encExpr(d.expr)}`,
      );
      break;
    case 'input':
      p.push(`"name":${JSON.stringify(d.name)}`, `"type":${encType(d.type)}`);
      if (d.fallback) p.push(`"fallback":${encExpr(d.fallback)}`);
      break;
    case 'diagnostic':
      p.push(
        `"name":${JSON.stringify(d.name)}`,
        `"params":[${d.params
          .map((dp) => `{"name":${JSON.stringify(dp.name)},"type":${encType(dp.type)}}`)
          .join(',')}]`,
        `"severity":${JSON.stringify(d.severity)}`,
        `"template":${encTemplate(d.template)}`,
      );
      break;
    case 'dimension':
      p.push(`"name":${JSON.stringify(d.name)}`);
      if (d.terms !== undefined) {
        p.push(
          `"terms":[${d.terms
            .map((tm) => `{"name":${JSON.stringify(tm.name)},"exp":${tm.exp}}`)
            .join(',')}]`,
        );
      }
      break;
    case 'unit':
      p.push(`"name":${JSON.stringify(d.name)}`);
      if (d.dim !== undefined) p.push(`"dim":${JSON.stringify(d.dim)}`);
      if (d.factor !== undefined) p.push(`"factor":${encExpr(d.factor)}`);
      if (d.base !== undefined) p.push(`"base":${JSON.stringify(d.base)}`);
      break;
    case 'import':
      p.push(`"from":${JSON.stringify(d.from)}`);
      if (d.names !== undefined) p.push(`"names":${encImportItems(d.names)}`);
      if (d.ns !== undefined) p.push(`"ns":${JSON.stringify(d.ns)}`);
      break;
    case 're_export':
      p.push(`"from":${JSON.stringify(d.from)}`, `"names":${encImportItems(d.names)}`);
      break;
  }
  if (d.exported) p.push(`"exported":true`);
  if (d.annotations?.length) p.push(`"annotations":${encAnns(d.annotations)}`);
  if (d.origin) p.push(`"origin":${encOrigin(d.origin)}`);
  return `{${p.join(',')}}`;
}

/** Validate and serialize `envelope` into canonical single-line `decl-ir/v1` UTF-8 JSON. */
export function serializeIr(envelope: IrEnvelope): string {
  const diags = validateIrEnvelope(envelope);
  if (diags.length) throw new Error(diags[0].message);
  const mods = envelope.modules.map((m) => {
    const mp = [
      `"id":${JSON.stringify(m.id)}`,
      `"declarations":[${m.declarations.map(encDecl).join(',')}]`,
    ];
    if (m.origin) mp.push(`"origin":${encOrigin(m.origin)}`);
    return `{${mp.join(',')}}`;
  });
  const exts = `[${envelope.extensions.map((x) => JSON.stringify(x)).join(',')}]`;
  return `{"ir_version":${JSON.stringify(envelope.ir_version)},"entry":${JSON.stringify(envelope.entry)},"modules":[${mods.join(',')}],"extensions":${exts}}`;
}

// ---------------- frontend bridges (.decl -> IrEnvelope) ----------------

/** Parse `.decl` source text, run surface checks (`E4052`), and lower into a single-module `IrEnvelope`. */
export function sourceToIr(source: string, moduleId = '<model>'): IrParseResult {
  const { decls, errors } = parseSource(source);
  if (errors.length) {
    const e = errors[0];
    return {
      ok: false,
      diagnostics: [
        makeCoreDiagnostic(moduleId, 'error', `${moduleId}: ${errors.length} parse error(s)`, '', {
          code: 'E2001',
          location: { file: moduleId, line: e.row + 1, col: e.col + 1 },
        }),
      ],
    };
  }
  const surf = sortDiags(checkSurface(decls));
  if (surf.length) {
    return {
      ok: false,
      diagnostics: surf.map((d) => diagToCoreDiagnostic(moduleId, d)),
    };
  }
  const mod = astToIrModule(moduleId, decls, moduleId);
  return {
    ok: true,
    envelope: { ir_version: IR_VERSION, entry: moduleId, modules: [mod], extensions: [] },
    diagnostics: [],
  };
}

/**
 * Load a file-backed `.decl` entry module and its imports/packages via the active `host` into
 * a self-contained multi-module `IrEnvelope`.
 */
export function universeToIr(entryPath: string): IrParseResult {
  const entryAbs = resolvePath(entryPath);
  const pkg = openPackageUniverse(entryAbs);
  const pre: Diag[] = pkg ? [...pkg.diags, ...verifyLock(pkg)] : [];
  if (pre.some((d) => d.severity === 'error')) {
    return {
      ok: false,
      diagnostics: sortDiags(pre).map((d) => diagToCoreDiagnostic(entryPath, d)),
    };
  }
  const loaded = loadModules(entryAbs, pkg?.resolver);
  if (loaded.diags.length || !loaded.entry) {
    return {
      ok: false,
      diagnostics: sortDiags(loaded.diags).map((d) => diagToCoreDiagnostic(entryPath, d)),
    };
  }
  const baseDir = pkg?.rootDir ?? dirname(entryAbs);
  const pathToId = new Map<string, string>();
  const usedIds = new Set<string>();
  for (const m of loaded.modules) {
    let rel = relative(baseDir, m.path).replace(/\\/g, '/');
    if (!rel || rel === '.') rel = basename(m.path);
    while (usedIds.has(rel)) rel = `${rel}#${usedIds.size}`;
    usedIds.add(rel);
    pathToId.set(m.path, rel);
  }
  const surfDiags: CoreDiagnostic[] = [];
  for (const m of loaded.modules) {
    const id = pathToId.get(m.path)!;
    for (const d of checkSurface(m.decls)) surfDiags.push(diagToCoreDiagnostic(id, d));
  }
  if (surfDiags.length) return { ok: false, diagnostics: surfDiags };

  const irModules: IrModule[] = loaded.modules.map((m) => {
    const id = pathToId.get(m.path)!;
    const rewrites = new Map<string, string>();
    const fromDir = dirname(m.path);
    for (const decl of m.decls) {
      if (decl.d !== 'import' && decl.d !== 're_export') continue;
      let target: string | null = null;
      if (decl.from.startsWith('./') || decl.from.startsWith('../')) {
        target = resolvePath(fromDir, decl.from);
      } else if (pkg?.resolver) {
        const res = pkg.resolver(decl.from, fromDir);
        if (typeof res === 'string') target = res;
      }
      if (target && pathToId.has(target)) rewrites.set(decl.from, pathToId.get(target)!);
    }
    return astToIrModule(id, m.decls, id, rewrites);
  });
  return {
    ok: true,
    envelope: {
      ir_version: IR_VERSION,
      entry: pathToId.get(loaded.entry.path)!,
      modules: irModules,
      extensions: [],
    },
    diagnostics: [],
  };
}
