// Binding, evaluation, validation, serialization (reference implementation;
// promoted from the Phase 0 spike, adapted to the tree-sitter AST).
import {
  ABSENT,
  DeferSig,
  Env,
  EvalErr,
  Taint,
  cmpPath,
  isArr,
  isClo,
  isMap,
  isQ,
  isRange,
  isRec,
  isRef,
  parsePath,
  pathStr,
  valueEq,
  keyOfVec,
  vecCombine,
  vecOfKey,
  patternError,
  compilePattern,
  mapKey,
  segText,
  dotSpellable,
  leafRecs,
} from './semantics.ts';
import type { RecInst, RT, Seg, Slot, Value } from './semantics.ts';
import type { Expr } from './ast.ts';
import { subsumes } from './subsume.ts';
import { RoundCache } from './qengine/rounds.ts';
import { Programs } from './qengine/programs.ts';
import type { Revisions } from './qengine/revisions.ts';
import type { Edits } from './qengine/edits.ts';

export type Scope = {
  inst: RecInst | null;
  locals: Map<string, any>;
  rootName: string;
  menv?: Env;
};

/** Per-constraint execution trace recorded when `tracePerConstraint` is enabled. */
export type ConstraintTraceEntry = {
  id: string;
  instance: string;
  type?: string;
  name: string;
  severity: 'error' | 'warn' | 'info';
  status: 'passed' | 'failed' | 'skipped';
  reads: string[];
};
/** the values `std.array.sort` orders: one primitive kind per call (§13.2) */
function isOrderable(x: any): boolean {
  return typeof x === 'bigint' || typeof x === 'number' || typeof x === 'string';
}
/** int and float by value, strings by code point (§4.5); a mix of kinds is a domain error */
function cmpPrim(x: any, y: any): number {
  if (typeof x === 'string' && typeof y === 'string') {
    const a = [...x],
      b = [...y];
    for (let i = 0; i < Math.min(a.length, b.length); i++) {
      const d = a[i].codePointAt(0)! - b[i].codePointAt(0)!;
      if (d !== 0) return d;
    }
    return a.length - b.length;
  }
  if (typeof x === 'string' || typeof y === 'string')
    throw new EvalErr('std.array.sort: elements must be of one kind', 'E5008');
  const p = typeof x === 'bigint' ? Number(x) : x;
  const q = typeof y === 'bigint' ? Number(y) : y;
  if (typeof x === 'bigint' && typeof y === 'bigint') return x < y ? -1 : x > y ? 1 : 0;
  return p < q ? -1 : p > q ? 1 : 0;
}
/** a stable sort (equal elements keep their order) */
function stableSort<T>(xs: T[], cmp: (a: T, b: T) => number): T[] {
  return xs
    .map((x, i) => ({ x, i }))
    .sort((a, b) => cmp(a.x, b.x) || a.i - b.i)
    .map((e) => e.x);
}
/** one `$referrers` edge: every referrer's path (keyed by its text) with the places its member refers to */
type Edge = Map<string, { path: Seg[]; refs: Seg[][] }>;
/** the references under a value: arrays and maps are traversed, records are not (§7.6) */
function refsIn(v: any, out: Seg[][]) {
  if (isRef(v)) out.push(v.segs);
  else if (isArr(v)) for (const x of v.items) refsIn(x, out);
  else if (isMap(v)) for (const x of v.entries.values()) refsIn(x, out);
}
function groupByType(insts: RecInst[]): Map<string, RecInst[]> {
  const out = new Map<string, RecInst[]>();
  for (const inst of insts) {
    if (!inst.typeName) continue;
    (out.get(inst.typeName) ?? out.set(inst.typeName, []).get(inst.typeName)!).push(inst);
  }
  return out;
}
function refsKey(refs: Seg[][]): string {
  return refs
    .map((r) => pathStr(r))
    .sort()
    .join('\n');
}
// a fingerprint of the queried edges, for detecting a round that repeats a
// previous one (a non-settling cycle, §7.6)
function edgesKey(edges: Map<string, Edge>): string {
  return [...edges.keys()]
    .sort()
    .map((k) => {
      const e = edges.get(k)!;
      return `${k}=${[...e.keys()]
        .sort()
        .map((pk) => `${pk}:${refsKey(e.get(pk)!.refs)}`)
        .join(';')}`;
    })
    .join('|');
}
function edgeEq(a: Edge, b: Edge): boolean {
  if (a.size !== b.size) return false;
  for (const [k, e] of a) {
    const f = b.get(k);
    if (!f || refsKey(e.refs) !== refsKey(f.refs)) return false;
  }
  return true;
}
/** the first referrer (canonical order) whose entry differs between two edges */
function edgeDiff(a: Edge, b: Edge): string {
  const paths = [...new Set([...a.keys(), ...b.keys()])]
    .map((k) => (a.get(k) ?? b.get(k))!.path)
    .sort(cmpPath);
  for (const p of paths) {
    const k = pathStr(p);
    const e = a.get(k),
      f = b.get(k);
    if (!e || !f || refsKey(e.refs) !== refsKey(f.refs)) return k;
  }
  return '';
}

export class Engine {
  env: Env;
  deferredSlots: { inst: RecInst; name: string }[] = [];
  // a root whose top-level expression mentions `$referrers` (directly, or
  // through a member it reads) defers like a slot: bound again in phase 2
  deferredRoots: { name: string; raw: any; rt: RT; sc: Scope; viaExpr: boolean }[] = [];
  // ---- dependency tracking (Phase 6 foundations; docs/tooling/02_repl.md §6) ----
  // every evaluation step — a slot being computed (`path.member`), a root
  // being bound (`root:name`), an instance's asserts (`assert:path`) —
  // records what it read: slots, roots, and `$referrers` queries by type
  // (`referrers:Type`); diagnostics carry the step that produced them
  reads = new Map<string, Set<string>>();
  // Sessions and retained reference rounds enable dependency recording.
  // Ordinary one-shot work avoids the per-slot graph allocation (F21).
  track = false;
  tracePerConstraint = false;
  constraintTrace: ConstraintTraceEntry[] = [];
  private whenSeq = 0;
  programs: Programs | null = null;
  revisions: Revisions | null = null;
  edits: Edits | null = null;
  private verifyingDepth = -1;
  /** Incremental reference rounds share the value cache and dependency graph. */
  roundCache: RoundCache | null = null;
  roundRoots: Set<string> | null = null;
  snapshotValue: ((v: Value) => Value) | null = null;
  readonly roundResets: (() => void)[] = [];
  computing: string[] = [];
  slotsByKey = new Map<string, { inst: RecInst; name: string }>();
  static slotKey(inst: RecInst, name: string): string {
    // inst.path is immutable, so pathStr is computed once per instance (F21)
    const slot = inst.slots.get(name);
    if (slot?.key !== undefined) return slot.key;
    const ps = inst._ps ?? (inst._ps = pathStr(inst.path));
    const key = `${ps}.${name}`;
    if (slot) slot.key = key;
    return key;
  }
  record(read: string) {
    if (!this.track || this.computing.length <= this.verifyingDepth) return;
    const top = this.computing[this.computing.length - 1];
    if (top) (this.reads.get(top) ?? this.reads.set(top, new Set()).get(top)!).add(read);
  }
  verifyReads<T>(f: () => T): T {
    const previous = this.verifyingDepth;
    this.verifyingDepth = this.computing.length;
    try {
      return f();
    } finally {
      this.verifyingDepth = previous;
    }
  }
  step<T>(key: string, f: () => T): T {
    this.computing.push(key);
    if (this.track) {
      if (this.roundCache) this.reads.delete(key);
      else this.reads.set(key, new Set());
    }
    try {
      return f();
    } finally {
      this.computing.pop();
    }
  }
  noReg = 0; // >0: binding for comparison only — do not register instances
  phase = 1; // 1: materialization; 2: universe complete, $referrers answers
  // ---- `$referrers` is answered in rounds (§7.6) ----
  // a round answers from a fixed snapshot — round 1 from what phase 1
  // materialized, every later round from the previous round's whole
  // universe, kept frozen in `prev` — never from what it creates itself;
  // rounds repeat until the queried edges stop changing (`Engine.evaluate`)
  prev: Engine | null = null;
  frozenRoots: Map<string, Value> | null = null;
  frozenRegistry: RecInst[] | null = null;
  /** a copied round's records by canonical path: where an answer is looked up */
  frozenIndex: Map<string, RecInst> | null = null;
  settled = false; // the last round: a reference into the snapshot resolves live
  snap: { insts: Map<string, RecInst[]>; edges: Map<string, Edge> } | null = null;
  queried = new Set<string>();
  // an inverse index of each edge, `T|m` -> (target path -> its referrers'
  // paths): built once from the edge so a `$referrers` query is a lookup, not
  // a scan of every candidate's refs (§7.6). Rebuilt per round with the engine.
  refIndex = new Map<string, Map<string, Seg[][]>>();
  // the edges being computed: a query for one of them from inside its own
  // computation is unanswerable in this round (the member is excluded)
  computingEdges = new Set<string>();
  // the depth of the forcing stack when each edge computation began: a
  // slot forcing below that depth waits on the answer the edge serves
  edgeBases: number[] = [];
  constEnvs = new Set<Env>();
  static readonly ROUNDS = 8;
  /** the roots this engine's expressions read: its own universe once frozen */
  get rootsMap(): Map<string, Value> {
    return this.frozenRoots ?? this.env.roots;
  }
  constructor(env: Env) {
    env.tagger = () => this.computing[this.computing.length - 1];
    this.env = env;
    env.constEval = (name: string) => this.forceConst(name, ''); // §4.13 elaboration-time constants
    env.exprEval = (e: Expr) => this.ev(e, { inst: null, locals: new Map(), rootName: '' });
  }

  // ---------- expression evaluation ----------
  ev(e: Expr, sc: Scope): any {
    if (e.e === 'lit') return e.v;
    if (this.programs) return this.programs.get(e)(this, sc);
    switch (e.e) {
      case 'unitlit': {
        let u: { key: string; toBase: number };
        try {
          u = this.env.unitInfo(e.unit);
        } catch (err: any) {
          throw new EvalErr(err.message);
        }
        return { __q: true, dim: u.key, value: e.num * u.toBase };
      }
      case 'paren':
        return this.ev(e.x, sc);
      case 'pattern':
        return { __pat: true, re: e.re };
      case 'mapcomp': {
        const entries: [string, any][] = [];
        const seen = new Set<string>(); // the keys so far: a scan would be quadratic
        const rec = (ci: number, locals: Map<string, any>) => {
          if (ci === e.clauses.length) {
            const k = this.ev(e.key, { ...sc, locals });
            if (typeof k !== 'string') throw new EvalErr('map key must be string');
            if (seen.has(k)) throw new EvalErr(`duplicate key ${k}`, 'E5004');
            seen.add(k);
            entries.push([k, this.ev(e.val, { ...sc, locals })]);
            return;
          }
          const cl = e.clauses[ci];
          for (const el of this.iterate(this.ev(cl.iter, { ...sc, locals }))) {
            const l2 = new Map(locals);
            l2.set(cl.v, el);
            if (cl.filters.every((f: Expr) => this.truthy(this.ev(f, { ...sc, locals: l2 }))))
              rec(ci + 1, l2);
          }
        };
        rec(0, sc.locals);
        return { __pre: 'obj', entries };
      }
      case 'template': {
        let s = '';
        for (const p of e.parts) s += typeof p === 'string' ? p : this.toStr(this.ev(p, sc));
        return s;
      }
      case 'name':
        return this.nameValue(e.name, sc);
      case 'ctx':
        return this.contextValue(e.name, sc);
      case 'referrers':
        return this.referrers(e.type, e.member, sc);
      case 'obj':
        return {
          __pre: 'obj',
          entries: e.entries.map((en) => [en.key, { __expr: en.val, scope: sc }]),
        };
      case 'spread':
        throw new EvalErr('spread outside an object literal');
      case 'arr':
        return {
          __pre: 'arr',
          items: e.items.map((it) => ({ spread: it.spread, v: { __expr: it.expr, scope: sc } })),
        };
      case 'comp': {
        const items: any[] = [];
        const rec = (ci: number, locals: Map<string, any>) => {
          if (ci === e.clauses.length) {
            items.push({ spread: false, v: { __expr: e.head, scope: { ...sc, locals } } });
            return;
          }
          const cl = e.clauses[ci];
          const iter = this.ev(cl.iter, { ...sc, locals });
          const elems = this.iterate(iter);
          for (const el of elems) {
            const l2 = new Map(locals);
            l2.set(cl.v, el);
            if (cl.filters.every((f) => this.truthy(this.ev(f, { ...sc, locals: l2 }))))
              rec(ci + 1, l2);
          }
        };
        rec(0, sc.locals);
        return { __pre: 'arr', items };
      }
      case 'if':
        return this.truthy(this.ev(e.c, sc)) ? this.ev(e.t, sc) : this.ev(e.f, sc);
      case 'match': {
        const subj = this.deref(this.ev(e.subject, sc));
        const run = (arm: { v: string; body: Expr }) => {
          const l2 = new Map(sc.locals);
          l2.set(arm.v, subj);
          return this.ev(arm.body, { ...sc, locals: l2 });
        };
        let catchAll: { v: string; body: Expr } | null = null;
        for (const arm of e.arms) {
          if (!arm.type) {
            catchAll = arm;
            continue;
          }
          if (this.memberOf(subj, (sc.menv ?? this.env).resolve(arm.type), sc)) return run(arm);
        }
        if (catchAll) return run(catchAll);
        throw new EvalErr('match: no arm matched');
      }
      case 'lambda':
        return { __clo: true, params: e.params, body: e.body, scope: sc };
      case 'un': {
        const x = this.ev(e.x, sc);
        if (e.op === '!') return !this.truthy(x);
        if (e.op === '-') return typeof x === 'bigint' ? -x : -x;
        if (e.op === '~') return ~(x as bigint);
        throw new EvalErr('un');
      }
      case 'bin': {
        if (e.op === '|>') {
          // first-argument insertion (§4.9)
          const call: Expr =
            e.r.e === 'call'
              ? { e: 'call', fn: e.r.fn, args: [e.l, ...e.r.args] }
              : { e: 'call', fn: e.r, args: [e.l] };
          return this.ev(call, sc);
        }
        return this.binop(e.op, e.l, e.r, sc);
      }
      case 'member': {
        const x0 = this.ev(e.x, sc);
        if (x0 && x0.__nsref) return this.nsValue(x0, e.name, sc);
        if (e.safe && (x0 === null || x0 === ABSENT)) return ABSENT;
        const x = this.deref(x0);
        return this.access(x, e.name);
      }
      case 'index': {
        // a literal (or document) operand is materialized before it is indexed
        const x = this.matVal(this.ev(e.x, sc));
        const i = this.ev(e.i, sc);
        if (isArr(x)) {
          const n = Number(i);
          if (n < 0 || n >= x.items.length) throw new EvalErr(`index ${n} out of bounds`, 'E5005');
          return x.items[n];
        }
        if (isMap(x)) return x.entries.has(i) ? x.entries.get(i) : ABSENT;
        if (isRec(x)) return this.access(x, i);
        throw new EvalErr('index on non-collection');
      }
      case 'call': {
        const args = e.args.map((a) => this.ev(a, sc));
        const fn = this.evCallee(e.fn, sc);
        return this.call(fn, args, sc);
      }
      case 'with': {
        const base = this.deref(this.ev(e.base, sc));
        if (!(base?.__pre === 'obj' || isMap(base) || isRec(base)))
          throw new EvalErr('with on non-record');
        return this.withValue(base, this.ev(e.patch, sc));
      }
    }
  }
  nameValue(name: string, sc: Scope): any {
    if (sc.locals.has(name)) return sc.locals.get(name);
    if (sc.inst) {
      const v = this.slotLookup(sc.inst, name);
      if (v !== undefined) return v;
    }
    const menv = sc.menv ?? this.env;
    const bound = this.moduleValue(menv, name, sc.rootName);
    if (bound !== undefined) return bound;
    if (name === 'std') return { __std: true, path: [] };
    if (this.rootsMap.has(name)) {
      this.record(`root:${name}`);
      return this.rootsMap.get(name);
    }
    const inp = this.demandInput(menv, name);
    if (inp !== undefined) return inp;
    throw new EvalErr(`unknown name ${name}`);
  }
  contextValue(name: string, sc: Scope): any {
    // $this / $parent / $root are references (§7.3): each denotes an
    // instance that contains the current one, so a value reading would
    // be a self-containing value; $key and $path are plain values
    const inst = sc.inst;
    if (name === '$this') {
      if (!inst) throw new EvalErr('$this outside a record instance', 'E4090');
      return { __ref: true, segs: inst.path };
    }
    if (name === '$parent') {
      if (!inst || !inst.parent)
        throw new EvalErr('$parent: the evaluation root has no owner', 'E4090');
      return { __ref: true, segs: inst.parent.path };
    }
    if (name === '$root') {
      if (!sc.rootName || !this.rootsMap.has(sc.rootName))
        throw new EvalErr('$root outside an evaluation root', 'E4090');
      return { __ref: true, segs: [sc.rootName] };
    }
    if (name === '$key') {
      // the key or index under which $this sits in its parent's
      // collection: the last path segment, present only when the
      // instance is a collection element (not a direct member)
      if (!inst || !inst.parent || inst.path.length < inst.parent.path.length + 2)
        throw new EvalErr('$key: the instance is not a collection element', 'E4090');
      const k = segText(inst.path[inst.path.length - 1]);
      return typeof k === 'number' ? BigInt(k) : k;
    }
    if (name === '$path') {
      if (!inst) throw new EvalErr('$path outside a record instance', 'E4090');
      return pathStr(inst.path);
    }
    throw new EvalErr(`unsupported context var ${name}`);
  }
  withValue(base: any, patch: any): any {
    if (base && base.__pre === 'obj') {
      // an unbound literal (e.g. a constructor func's result):
      // merge entries directly, still unbound
      const entries: [string, any][] = this.entriesOf(base).map(([k, v]: any) => [k, v]);
      for (const [k, v] of this.entriesOf(patch)) {
        const i = entries.findIndex(([n]) => n === k);
        if (i >= 0) entries[i] = [k, v];
        else entries.push([k, v]);
      }
      return { __pre: 'obj', entries };
    }
    if (isMap(base)) {
      // a literal no record type claimed: its entries, updated, still unbound
      const entries: [string, any][] = [...base.entries.entries()].map(([k, v]: any) => [k, v]);
      for (const [k, v] of this.entriesOf(patch)) {
        const i = entries.findIndex(([n]) => n === k);
        if (i >= 0) entries[i] = [k, v];
        else entries.push([k, v]);
      }
      return { __pre: 'obj', entries };
    }
    if (!isRec(base)) throw new EvalErr('with on non-record');
    const entries: [string, any][] = [];
    for (const n of base.entryOrder) {
      if (base.extras.has(n)) {
        entries.push([n, base.extras.get(n)]);
        continue;
      }
      const s = base.slots.get(n)!;
      if (s.kind === 'der') continue; // derived: dropped, recomputed downstream
      if (s.state === 'absent') continue;
      entries.push([n, this.forceSlot(base, n)]);
    }
    for (const m of base.rt.members) {
      // defaulted members not in entryOrder
      if (
        m.kind === 'dflt' &&
        !entries.some(([k]) => k === m.name) &&
        base.slots.get(m.name)?.state !== 'absent'
      )
        entries.push([m.name, this.forceSlot(base, m.name)]);
    }
    for (const [k, v] of this.entriesOf(patch)) {
      const i = entries.findIndex(([n]) => n === k);
      if (i >= 0) entries[i] = [k, v];
      else entries.push([k, v]);
    }
    return { __pre: 'obj', entries };
  }
  // the entries of an unbound object literal with its spreads (§4.2) expanded
  // in place: a spread copies the entries of an object-valued operand — a
  // record's value members (hidden ones are not entries), a map's entries, or
  // another literal's — and a key produced twice is E5004. Expanded once per
  // literal; spread operands evaluate in the literal's own scope.
  entriesOf(x: any): [string, any][] {
    if (x.flat) return x.flat;
    const isSpread = (v: any) => v && v.__expr && v.__expr.e === 'spread';
    if (!x.entries.some(([, v]: any) => isSpread(v))) return (x.flat = x.entries);
    const out: [string, any][] = [];
    const seen = new Set<string>();
    const put = (k: string, v: any) => {
      if (seen.has(k)) throw new EvalErr(`duplicate key ${k}`, 'E5004');
      seen.add(k);
      out.push([k, v]);
    };
    for (const [k, v] of x.entries) {
      if (!isSpread(v)) {
        put(k, v);
        continue;
      }
      const s = this.deref(this.ev(v.__expr.expr, v.scope));
      for (const [k2, v2] of this.spreadEntries(s)) put(k2, v2);
    }
    return (x.flat = out);
  }
  spreadEntries(s: any): [string, any][] {
    if (s && s.__pre === 'obj') return this.entriesOf(s);
    if (s && s.__jobj) return s.entries;
    if (isMap(s)) return [...s.entries.entries()].map(([k, v]: any) => [k, v]);
    if (isRec(s)) {
      // the value's entries in serialization order (§10.3): supplied members in
      // document order, then the members evaluation materialized, in
      // declaration order — every value member, hidden ones never
      const entries: [string, any][] = [];
      const seen = new Set<string>();
      const take = (n: string) => {
        if (seen.has(n)) return;
        seen.add(n);
        if (s.extras.has(n)) {
          entries.push([n, s.extras.get(n)]);
          return;
        }
        const slot = s.slots.get(n);
        if (!slot || slot.hidden) return;
        const v = this.forceSlot(s, n);
        if (slot.state !== 'absent') entries.push([n, v]);
      };
      for (const n of s.entryOrder) take(n);
      for (const m of s.rt.members) take(m.name);
      return entries;
    }
    throw new EvalErr('spread of a non-object value');
  }
  // does a value belong to a type? (match arm selection) — bound records
  // answer by their bound type; raw values by a silent trial binding
  memberOf(v: any, rt: RT, sc: Scope): boolean {
    if (isRec(v)) return subsumes(this.env, v.rt, rt);
    const mark = this.env.diagnostics.length;
    this.noReg++;
    try {
      this.bind(v, rt, ['<match>'], null, sc);
      return true;
    } catch {
      return false;
    } finally {
      this.noReg--;
      this.env.diagnostics.length = mark;
    }
  }
  evCallee(e: Expr, sc: Scope): any {
    if (this.programs) return this.programs.callee(e)(this, sc);
    if (e.e === 'member') {
      const x = this.evCallee(e.x, sc);
      if (x && x.__std) return { __std: true, path: [...x.path, e.name] };
      if (x && x.__nsref) return this.nsValue(x, e.name, sc);
      return this.access(this.deref(x), e.name);
    }
    return this.ev(e, sc);
  }
  // module-level value lookup in a module's own scope (consts, funcs,
  // imports, namespaces) — undefined when the name is not module-bound
  moduleValue(menv: Env, name: string, rootName: string): any {
    if (menv.consts.has(name)) return this.forceConstIn(menv, name, rootName);
    if (menv.funcs.has(name)) {
      const f = menv.funcs.get(name)!;
      return {
        __clo: true,
        params: f.params.map((p) => p.name),
        body: f.body,
        scope: { inst: null, locals: new Map(), rootName, menv },
      };
    }
    const im = menv.imports.get(name);
    if (im) {
      const v = this.moduleValue(im.env, im.name, rootName);
      if (v !== undefined) return v;
      if (this.rootsMap.has(im.name)) {
        this.record(`root:${im.name}`);
        return this.rootsMap.get(im.name);
      } // imported output/input root
      return this.demandInput(im.env, im.name);
    }
    const ns = menv.namespaces.get(name);
    if (ns) return { __nsref: true, ...ns };
    return undefined;
  }
  nsValue(ns: any, name: string, sc: Scope): any {
    const ex = ns.exports.get(name);
    if (!ex) throw new EvalErr(`namespace has no export ${name}`);
    const v = this.moduleValue(ex.env, ex.name, sc.rootName);
    if (v !== undefined) return v;
    if (this.rootsMap.has(ex.name)) {
      this.record(`root:${ex.name}`);
      return this.rootsMap.get(ex.name);
    }
    const inp = this.demandInput(ex.env, ex.name);
    if (inp !== undefined) return inp;
    throw new EvalErr(`${name} is not a value`);
  }
  // an input demanded by evaluation (§5.6, §9.4): the bound document if
  // the tool bound one, else its fallback — bound on first demand and
  // memoized as a root; a fallback-less unbound input is E5006 at the
  // demanding path. Returns undefined when `name` is not an input.
  failedInputs = new Set<string>();
  demandInput(menv: Env, name: string): any {
    const decl = menv.inputs.get(name);
    if (!decl) return undefined;
    this.record(`root:${name}`);
    if (this.rootsMap.has(name)) return this.rootsMap.get(name);
    if (this.failedInputs.has(name)) throw new Taint();
    if (!decl.fallback) throw new EvalErr(`input ${name} is not bound`, 'E5006');
    const sc: Scope = { inst: null, locals: new Map(), rootName: name, menv };
    try {
      const produce = () =>
        this.bind(this.ev(decl.fallback!, sc), menv.resolve(decl.type), [name], null, sc);
      const v = this.step(`root:${name}`, () =>
        this.edits ? this.edits.root(this, name, decl.fallback, true, produce) : produce(),
      );
      this.env.roots.set(name, v);
      return v;
    } catch (e) {
      if (e instanceof Taint) this.failedInputs.add(name);
      throw e;
    }
  }
  // bind an evaluation root (an output's expression, or an input's
  // document / fallback): a failing root is reported at its own path and
  // left unset — its demanders are tainted, nothing else is
  bindRoot(name: string, raw: any, rt: RT, sc: Scope, viaExpr: boolean) {
    if (this.roundRoots && !this.roundRoots.has(name)) return;
    try {
      const produce = () =>
        viaExpr
          ? this.bind(this.ev(raw, sc), rt, [name], null, sc)
          : this.bind(raw, rt, [name], null, sc);
      const v = this.step(`root:${name}`, () =>
        this.edits ? this.edits.root(this, name, raw, viaExpr, produce) : produce(),
      );
      this.env.roots.set(name, v);
    } catch (e) {
      if (e instanceof EvalErr)
        this.env.report({
          severity: 'error',
          message: e.message,
          path: name,
          code: (e as any).code,
        });
      else if (e instanceof DeferSig) {
        if (this.phase < 2) this.deferredRoots.push({ name, raw, rt, sc, viaExpr });
      } else if (!(e instanceof Taint)) throw e;
    }
  }
  /** phase 2: the roots that deferred are bound again (after the deferred slots) */
  bindDeferredRoots() {
    for (const d of this.deferredRoots.splice(0))
      this.bindRoot(d.name, d.raw, d.rt, d.sc, d.viaExpr);
  }
  // quantity arithmetic (§3.16): +/-/compare need equal dimensions;
  // * and / compose exponent vectors; a vector cancelling to zero is a
  // plain number; a bare int/float scales a quantity
  qArith(op: string, l: any, r: any): any {
    if (op === '+' || op === '-') {
      if (!isQ(l) || !isQ(r)) throw new EvalErr(`\`${op}\` mixes quantity and plain number`);
      if (l.dim !== r.dim)
        throw new EvalErr(`quantity dimension mismatch: ${l.dim || '1'} vs ${r.dim || '1'}`);
      return { __q: true, dim: l.dim, value: op === '+' ? l.value + r.value : l.value - r.value };
    }
    if (['<', '<=', '>', '>='].includes(op)) {
      if (!isQ(l) || !isQ(r) || l.dim !== r.dim)
        throw new EvalErr('quantity dimension mismatch in comparison');
      if (op === '<') return l.value < r.value;
      if (op === '<=') return l.value <= r.value;
      if (op === '>') return l.value > r.value;
      return l.value >= r.value;
    }
    const num = (x: any) => (typeof x === 'number' ? x : typeof x === 'bigint' ? Number(x) : null);
    const lm = isQ(l) ? l.value : num(l);
    const rm = isQ(r) ? r.value : num(r);
    if (lm === null || rm === null) throw new EvalErr(`bad operands for ${op}`);
    if (op === '/' && rm === 0) throw new EvalErr('division by zero', 'E5001');
    const vec = vecCombine(
      isQ(l) ? vecOfKey(l.dim) : {},
      isQ(r) ? vecOfKey(r.dim) : {},
      op === '*' ? 1 : -1,
    );
    const value = op === '*' ? lm * rm : lm / rm;
    if (!isFinite(value)) throw new EvalErr('non-finite', 'E5002');
    const key = keyOfVec(vec);
    return key === '' ? value : { __q: true, dim: key, value };
  }
  iterate(v: any): any[] {
    if (v && v.__pre) return this.matArr(v);
    if (isArr(v)) return v.items;
    if (isRange(v)) {
      const out: any[] = [];
      for (let i = v.lo; i < v.hi + (v.excl ? 0n : 1n); i++) out.push(i);
      return out;
    }
    if (Array.isArray(v?.items)) return v.items;
    throw new EvalErr('not iterable');
  }
  truthy(v: any): boolean {
    if (typeof v === 'boolean') return v;
    throw new EvalErr('non-bool condition');
  }
  binop(op: string, le: Expr, re: Expr, sc: Scope): any {
    if (op === '&&') return this.truthy(this.ev(le, sc)) ? this.truthy(this.ev(re, sc)) : false;
    if (op === '||') return this.truthy(this.ev(le, sc)) ? true : this.truthy(this.ev(re, sc));
    if (op === '??') {
      const l = this.ev(le, sc);
      return l === ABSENT || l === null ? this.ev(re, sc) : l;
    }
    return this.applyBin(op, this.ev(le, sc), this.ev(re, sc));
  }
  equalValues(a: Value, b: Value): boolean {
    // Structural equality observes cached record contents without forcing
    // members. Track this aggregate read without changing evaluation order.
    if (
      this.edits &&
      this.track &&
      this.computing.length &&
      ((isRec(a) && isRec(b)) || (isArr(a) && isArr(b)) || (isMap(a) && isMap(b)))
    ) {
      const observe = (v: Value): void => {
        if (isRec(v)) this.record(`value:${pathStr(v.path)}`);
        else if (isArr(v)) v.items.forEach(observe);
        else if (isMap(v)) [...v.entries.values()].forEach(observe);
      };
      observe(a);
      observe(b);
    }
    return valueEq(a, b);
  }
  applyBin(op: string, l: any, r: any): any {
    if (op === '..' || op === '..<') return { __range: true, lo: l, hi: r, excl: op === '..<' };
    if (op === 'matches') {
      if (typeof l !== 'string' || !r || !r.__pat)
        throw new EvalErr('matches needs a string and a pattern');
      const bad = patternError(r.re);
      if (bad) throw new EvalErr(`malformed pattern /${r.re}/: ${bad}`, 'E4119');
      return compilePattern(r.re).test(l);
    }
    if (op === '==' || op === '!=') {
      // Preserve reference identity (§4.5): matVal dereferences its operand.
      // Only ordinary values need literal materialization for structural equality.
      const equal =
        isRef(l) || isRef(r)
          ? this.equalValues(l, r)
          : this.equalValues(this.matVal(l), this.matVal(r));
      return op === '==' ? equal : !equal;
    }
    if (op === 'in') {
      if (isRef(r)) r = this.deref(r); // the container may be reached through a reference ($this, $parent)
      if (isRange(r)) return l >= r.lo && (r.excl ? l < r.hi : l <= r.hi);
      if (r && r.__pre) return this.matArr(r).some((x: any) => this.equalValues(l, x));
      if (isArr(r)) return r.items.some((x: any) => this.equalValues(l, x));
      if (isMap(r)) return r.entries.has(l);
      if (isRec(r)) {
        const s = r.slots.get(l);
        return !!s && this.forceState(r, l) !== 'absent';
      }
      throw new EvalErr('in: bad container');
    }
    if (l === ABSENT || r === ABSENT) throw new EvalErr('absent consumed');
    if ((isQ(l) || isQ(r)) && ['+', '-', '*', '/', '<', '<=', '>', '>='].includes(op))
      return this.qArith(op, l, r);
    const bothI = typeof l === 'bigint' && typeof r === 'bigint';
    const bothF = typeof l === 'number' && typeof r === 'number';
    const bothS = typeof l === 'string' && typeof r === 'string';
    switch (op) {
      case '+':
        if (bothS) return l + r;
        if (bothI || bothF) return (l as any) + r;
        break;
      case '-':
        if (bothI || bothF) return (l as any) - r;
        break;
      case '*':
        if (bothI || bothF) return (l as any) * r;
        break;
      case '/':
        if (bothI) {
          if (r === 0n) throw new EvalErr('division by zero', 'E5001');
          const q = l / (r as bigint);
          return q;
        }
        if (bothF) {
          if (r === 0) throw new EvalErr('division by zero', 'E5001');
          const q = l / (r as number);
          if (!isFinite(q)) throw new EvalErr('non-finite', 'E5002');
          return q;
        }
        break;
      case '%':
        if (bothI) {
          if (r === 0n) throw new EvalErr('mod zero', 'E5001');
          return l % (r as bigint);
        }
        break;
      case '<':
      case '<=':
      case '>':
      case '>=': {
        if (bothI || bothF || bothS) {
          if (op === '<') return l < r;
          if (op === '<=') return l <= r;
          if (op === '>') return l > r;
          return l >= r;
        }
        if (isQ(l) && isQ(r) && l.dim === r.dim) {
          if (op === '<') return l.value < r.value;
          if (op === '<=') return l.value <= r.value;
          if (op === '>') return l.value > r.value;
          return l.value >= r.value;
        }
        break;
      }
      case '&':
        if (bothI) return l & (r as bigint);
        break;
      case '|':
        if (bothI) return l | (r as bigint);
        break;
      case '^':
        if (bothI) return l ^ (r as bigint);
        break;
      case '<<':
        if (bothI) return l << (r as bigint);
        break;
      case '>>':
        if (bothI) return l >> (r as bigint);
        break;
    }
    throw new EvalErr(`bad operands for ${op}`);
  }
  toStr(v: any): string {
    if (typeof v === 'string') return v;
    if (typeof v === 'bigint') return v.toString();
    if (typeof v === 'number') return String(v);
    if (typeof v === 'boolean') return String(v);
    throw new EvalErr('template: non-convertible');
  }
  deref(v: any): any {
    if (isRef(v)) {
      if (this.roundCache && (v.inverseRef || v.snap)) {
        this.record('round:reference');
        if (v.inverseRef && !v.roundRef) this.record('round:nested');
      }
      const target =
        v.snap && !this.settled
          ? (v.snap as Engine).muted(() => (v.snap as Engine).resolveSegs(v.segs))
          : this.resolveSegs(v.segs);
      if (target === undefined) throw new EvalErr(`dangling reference ${pathStr(v.segs)}`, 'E6002');
      return target;
    }
    return v;
  }
  // the value at a place; undefined when there is none (an absent optional
  // member counts as none — §7.5). Lenient about segment kinds: engine-built
  // paths are canonical by construction
  resolveSegs(segs: Seg[]): any {
    // A copied round holds the records an answer can name, by path.
    if (this.frozenIndex) return this.frozenIndex.get(pathStr(segs));
    this.record(`root:${segText(segs[0])}`);
    let cur: any = this.rootsMap.get(segs[0] as string);
    for (let i = 1; i < segs.length && cur !== undefined; i++) {
      const s = segText(segs[i]);
      if (isRec(cur))
        cur = cur.slots.has(s as string) ? this.forceSlot(cur, s as string) : undefined;
      else if (isArr(cur)) cur = cur.items[s as number];
      else if (isMap(cur)) cur = cur.entries.get(s);
      else cur = undefined;
      if (cur === ABSENT) cur = undefined;
      if (isRef(cur)) cur = this.deref(cur);
    }
    return cur;
  }
  // a path from a document must be canonical (§7.2, §7.5): a map key
  // bracketed, a record member dotted when the dot can spell it and
  // bracketed otherwise, an array index numeric — any other spelling does
  // not resolve
  resolveCanonical(segs: Seg[]): any {
    this.record(`root:${segText(segs[0])}`);
    let cur: any = this.rootsMap.get(segs[0] as string);
    for (let i = 1; i < segs.length && cur !== undefined; i++) {
      const s = segs[i];
      if (isRec(cur)) {
        if (typeof s === 'number') return undefined;
        const name = segText(s) as string;
        if ((typeof s === 'object') === dotSpellable(name)) return undefined;
        cur = cur.slots.has(name) ? this.forceSlot(cur, name) : undefined;
      } else if (isArr(cur)) cur = typeof s === 'number' ? cur.items[s] : undefined;
      else if (isMap(cur)) cur = typeof s === 'object' ? cur.entries.get(s.key) : undefined;
      else cur = undefined;
      if (cur === ABSENT) cur = undefined;
      if (isRef(cur)) cur = this.deref(cur);
    }
    return cur;
  }
  access(x: any, name: string): any {
    if (isRec(x)) {
      if (x.slots.has(name)) return this.forceSlot(x, name); // ABSENT when the member is absent
      if (x.extras.has(name)) throw new EvalErr(`opaque field ${name} accessed`);
      // a member the record's type does not declare: the checker admitted the
      // read against a bound that declares it optional, so it is absent (§4.10)
      return ABSENT;
    }
    if (x && x.__pre === 'obj') {
      // unbound literal (e.g. std.map.entries records)
      const en = this.entriesOf(x).find(([k]: any) => k === name);
      if (!en) return ABSENT;
      const v = en[1];
      return v && v.__expr ? this.ev(v.__expr, v.scope) : v;
    }
    if (isMap(x)) {
      // a literal that no record type claimed is a map at evaluation time
      // while the checker typed its members by name; the name reads the entry
      return x.entries.has(name) ? x.entries.get(name) : ABSENT;
    }
    if (x === null) throw new EvalErr('member access on null');
    if (x === ABSENT) return ABSENT;
    throw new EvalErr(`member access on non-record (${name})`);
  }
  slotLookup(inst: RecInst, name: string): any {
    // nearest-enclosing-instance-first: walk the ownership chain
    for (let cur: RecInst | null = inst; cur; cur = cur.parent) {
      if (cur.slots.has(name)) return this.forceSlot(cur, name); // ABSENT when the member is absent
    }
    return undefined;
  }
  call(fn: any, args: any[], sc: Scope): any {
    if (isClo(fn)) {
      const locals = new Map(fn.scope.locals);
      fn.params.forEach((p: string, i: number) => locals.set(p, args[i]));
      return this.ev(fn.body, { ...fn.scope, locals });
    }
    if (fn && fn.__nat) return fn.__nat(args);
    if (fn && fn.__std) return this.std(fn.path.join('.'), args, sc);
    throw new EvalErr('call of non-function');
  }
  std(name: string, a: any[], sc: Scope): any {
    const domain = (msg: string): never => {
      throw new EvalErr(`std.${name}: ${msg}`, 'E5008');
    };
    switch (name) {
      case 'array.count':
        return BigInt(this.matArr(a[0]).length);
      case 'array.all':
        return this.matArr(a[0]).every((x) => this.truthy(this.call(a[1], [x], sc)));
      case 'array.any':
        return this.matArr(a[0]).some((x) => this.truthy(this.call(a[1], [x], sc)));
      case 'array.filter':
        return {
          __arr: true,
          items: this.matArr(a[0]).filter((x) => this.truthy(this.call(a[1], [x], sc))),
          path: [],
        };
      case 'array.all_distinct': {
        const items = this.matArr(a[0]);
        for (let i = 0; i < items.length; i++)
          for (let j = i + 1; j < items.length; j++)
            if (this.equalValues(items[i], items[j])) return false;
        return true;
      }
      case 'array.sum': {
        const items = this.matArr(a[0]);
        if (items.length === 0) return 0n;
        return items.reduce((acc: any, x: any) => acc + x, typeof items[0] === 'number' ? 0 : 0n);
      }
      case 'array.fold':
        return this.matArr(a[0]).reduce((acc, x) => this.call(a[2], [acc, x], sc), a[1]);
      case 'array.sort': {
        const items = this.matArr(a[0]).map((x) => this.matVal(x));
        for (const x of items)
          if (!isOrderable(x)) domain('elements must be int, float, or string');
        return { __arr: true, items: stableSort(items, (x, y) => cmpPrim(x, y)), path: [] };
      }
      case 'array.sort_by': {
        const items = this.matArr(a[0]);
        const keyed = items.map((x) => ({ x, k: this.matVal(this.call(a[1], [x], sc)) }));
        for (const e of keyed) if (!isOrderable(e.k)) domain('keys must be int, float, or string');
        return {
          __arr: true,
          items: stableSort(keyed, (p, q) => cmpPrim(p.k, q.k)).map((e) => e.x),
          path: [],
        };
      }
      case 'array.unique': {
        const out: any[] = [];
        for (const x of this.matArr(a[0]))
          if (!out.some((y) => this.equalValues(y, x))) out.push(x);
        return { __arr: true, items: out, path: [] };
      }
      case 'array.reverse':
        return { __arr: true, items: [...this.matArr(a[0])].reverse(), path: [] };
      case 'map.keys':
        return { __arr: true, items: [...this.matMap(a[0]).entries.keys()], path: [] };
      case 'map.values':
        return { __arr: true, items: [...this.matMap(a[0]).entries.values()], path: [] };
      case 'string.length':
        return BigInt([...a[0]].length);
      case 'string.of':
        return this.toStr(a[0]);
      case 'string.join':
        return this.matArr(a[0]).join(a[1]);
      case 'string.starts_with':
        return (a[0] as string).startsWith(a[1] as string);
      case 'string.ends_with':
        return (a[0] as string).endsWith(a[1] as string);
      case 'string.contains':
        return (a[0] as string).includes(a[1] as string);
      case 'string.split': {
        if (a[1] === '') return domain('separator must be non-empty');
        return { __arr: true, items: (a[0] as string).split(a[1] as string), path: [] };
      }
      case 'ref.path': {
        if (!isRef(a[0])) throw new EvalErr('ref.path on non-reference');
        return pathStr(a[0].segs);
      }
      case 'math.abs':
        return typeof a[0] === 'bigint' ? (a[0] < 0n ? -a[0] : a[0]) : Math.abs(a[0]);
      case 'math.min':
        return a[0] < a[1] ? a[0] : a[1];
      case 'math.max':
        return a[0] > a[1] ? a[0] : a[1];
      case 'math.clog2': {
        const n = a[0];
        if (typeof n !== 'bigint' || n < 1n) return domain(`n >= 1 required, got ${n}`);
        let k = 0n;
        while (1n << k < n) k++;
        return k;
      }
      case 'math.floor':
        return BigInt(Math.floor(a[0]));
      case 'math.ceil':
        return BigInt(Math.ceil(a[0]));
      case 'math.round': {
        const x = a[0] as number;
        const f = Math.floor(x),
          frac = x - f;
        // ties to even (banker's rounding — deterministic, §13.3)
        const r = frac > 0.5 ? f + 1 : frac < 0.5 ? f : f % 2 === 0 ? f : f + 1;
        return BigInt(r);
      }
      case 'int.of': {
        const x = a[0];
        if (typeof x !== 'number' || !Number.isInteger(x))
          return domain(`no fractional part allowed, got ${x}`);
        return BigInt(x);
      }
      case 'int.at_least': {
        const n = a[0] as bigint;
        return { __nat: (args: any[]) => args[0] >= n };
      }
      case 'int.at_most': {
        const n = a[0] as bigint;
        return { __nat: (args: any[]) => args[0] <= n };
      }
      case 'float.of': {
        const v = Number(a[0] as bigint);
        if (!isFinite(v)) return domain(`magnitude outside binary64 range`);
        return v;
      }
      case 'map.entries': {
        const m = this.matMap(a[0]);
        return {
          __arr: true,
          items: [...m.entries.entries()].map(([k, v]: any) => ({
            __pre: 'obj',
            entries: [
              ['key', k],
              ['value', v],
            ],
          })),
          path: [],
        };
      }
      case 'object.merge':
        return this.deepMerge(a[0], a[1]);
      default:
        throw new EvalErr(`std.${name} does not exist`);
    }
  }
  // std.object.merge (§13.7): per member — one side only → taken; both:
  // records recurse, everything else patch wins whole; derived members
  // are dropped (recomputed on the result); opacity of extras preserved
  deepMerge(base0: any, patch0: any): any {
    const base = this.matRec(base0),
      patch = this.matRec(patch0);
    const val = (r: RecInst, n: string): any => {
      if (r.extras.has(n)) return r.extras.get(n);
      const s = r.slots.get(n);
      if (!s || s.kind === 'der') return undefined;
      const v = this.forceSlot(r, n);
      return s.state === 'absent' ? undefined : v;
    };
    const names: string[] = [];
    for (const n of base.entryOrder) if (!names.includes(n)) names.push(n);
    for (const m of base.rt.members)
      if (m.kind === 'dflt' && !names.includes(m.name)) names.push(m.name);
    for (const n of patch.entryOrder) if (!names.includes(n)) names.push(n);
    for (const m of patch.rt.members)
      if (m.kind === 'dflt' && !names.includes(m.name)) names.push(m.name);
    const entries: [string, any][] = [];
    for (const n of names) {
      if (base.slots.get(n)?.kind === 'der' || patch.slots.get(n)?.kind === 'der') continue;
      const bv = val(base, n),
        pv = val(patch, n);
      if (bv !== undefined && pv !== undefined && isRec(this.deref(bv)) && isRec(this.deref(pv)))
        entries.push([n, this.deepMerge(bv, pv)]);
      else if (pv !== undefined) entries.push([n, pv]);
      else if (bv !== undefined) entries.push([n, bv]);
    }
    return { __pre: 'obj', entries };
  }
  // an unmaterialized literal read as a value is materialized once and cached
  // on the pre-value (as matArr/matMap do): a large computed structure read by
  // many consumers would otherwise be re-materialized on every read (F21)
  matVal(v: any): any {
    const d = this.deref(v);
    if (d && d.__pre)
      return d.flatValue ?? (d.flatValue = this.materialize(d, [], null, null as any));
    if (d && d.__jobj) return this.materialize(d, [], null, null as any);
    return d;
  }
  matRec(v: any): RecInst {
    let d = this.deref(v);
    if (d && d.__pre) d = d.flatValue ?? (d.flatValue = this.materialize(d, [], null, null as any));
    else if (d && d.__jobj) d = this.materialize(d, [], null, null as any);
    if (isRec(d)) return d;
    throw new EvalErr('std.object.merge: expected records', 'E5008');
  }
  // an unmaterialized literal read as a value is materialized once: its
  // elements are pure, and a chain of spreads (a fold accumulating an array)
  // would otherwise re-evaluate every level at every read
  matArr(v: any): any[] {
    let d = this.deref(v);
    if (d && d.__pre) {
      if (!d.flatValue) d.flatValue = this.materialize(d, [], null, null as any);
      d = d.flatValue;
    }
    if (isArr(d)) return d.items;
    throw new EvalErr('expected array');
  }
  matMap(v: any): any {
    let d = this.deref(v);
    if (d && d.__pre) {
      if (!d.flatValue) d.flatValue = this.materialize(d, [], null, null as any);
      d = d.flatValue;
    }
    if (isMap(d)) return d;
    if (isRec(d)) {
      // a record reads as the map of its value entries (§3.17)
      return { __map: true, entries: new Map(this.spreadEntries(d)), path: d.path };
    }
    throw new EvalErr('expected map');
  }

  // ---------- referrers ----------
  referrers(typeName: string, member: string, sc: Scope): any {
    if (this.phase < 2) throw new DeferSig(); // universe not fully materialized yet
    this.record(
      this.roundCache || this.tracePerConstraint
        ? `edge:${typeName}|${member}|${pathStr(sc.inst!.path)}`
        : `referrers:${typeName}`,
    );
    const self = sc.inst!;
    const key = `${typeName}|${member}`;
    let inv = this.refIndex.get(key);
    if (!inv) {
      // The snapshot and its inverse are immutable within a round. Acquire
      // the edge only when building the inverse, not on every target lookup.
      const edge = this.snapEdge(typeName, member);
      // one pass over the edge inverts it: each referrer is filed under every
      // distinct place its member refers to, so the query below is O(1)
      inv = new Map();
      for (const e of edge.values()) {
        const seen = new Set<string>();
        for (const r of e.refs) {
          const tk = pathStr(r);
          if (seen.has(tk)) continue;
          seen.add(tk);
          const arr = inv.get(tk);
          if (arr) arr.push(e.path);
          else inv.set(tk, [e.path]);
        }
      }
      this.refIndex.set(key, inv);
    }
    const out = (inv.get(pathStr(self.path)) ?? []).slice();
    out.sort(cmpPath);
    const items = out.map((p) => ({
      __ref: true,
      segs: p,
      snap: this.prev,
      roundRef: true,
      inverseRef: true,
    }));
    return { __arr: true, items, path: [] };
  }
  /** the edge `T|m` of the snapshot: computed from its instances on first demand */
  snapEdge(typeName: string, member: string): Edge {
    if (!this.snap) this.takeSnapshot(new Map()); // a lazy session: what is materialized
    const key = `${typeName}|${member}`;
    this.queried.add(key);
    let edge = this.snap!.edges.get(key);
    if (!edge) {
      if (this.computingEdges.has(key)) throw new DeferSig();
      this.computingEdges.add(key);
      this.edgeBases.push(this.computing.length);
      try {
        edge = this.edgeOf(this.snap!.insts.get(typeName) ?? [], member);
      } finally {
        this.edgeBases.pop();
        this.computingEdges.delete(key);
      }
      this.snap!.edges.set(key, edge);
    }
    return edge;
  }
  /** the snapshot's instances: the previous round's universe, else what is materialized now */
  takeSnapshot(edges: Map<string, Edge>) {
    this.refIndex.clear();
    this.snap = { insts: groupByType(this.prev?.frozenRegistry ?? this.env.registry), edges };
  }
  /** every candidate's path with the places its member refers to (an invalid member: excluded silently, §6.6) */
  edgeOf(insts: RecInst[], member: string): Edge {
    const out: Edge = new Map();
    for (const cand of insts) {
      const slot = cand.slots.get(member);
      if (!slot || slot.state === 'forcing') continue; // in computation: needs this very edge
      let v: any;
      try {
        v = this.forceSlot(cand, member);
      } catch {
        continue;
      }
      const refs: Seg[][] = [];
      refsIn(v, refs);
      out.set(pathStr(cand.path), { path: cand.path, refs });
    }
    return out;
  }
  /** the queried edges over this round's universe, answered from its snapshot */
  liveEdges(): Map<string, Edge> {
    const out = new Map<string, Edge>();
    for (;;) {
      const todo = [...this.queried].filter((k) => !out.has(k));
      if (todo.length === 0) return out;
      const insts = groupByType(this.env.registry);
      for (const key of todo) {
        const [t, m] = key.split('|');
        out.set(key, this.edgeOf(insts.get(t) ?? [], m));
      } // forcing may have materialized more, and queried more
    }
  }
  /** phase 2, one round: the deferred slots and roots, then everything; stable when the queried edges did not change */
  settle(roots: () => Iterable<any>, edges = new Map<string, Edge>()) {
    this.phase = 2;
    this.takeSnapshot(edges);
    for (const d of this.deferredSlots.splice(0)) this.forceSlotSafe(d.inst, d.name);
    this.bindDeferredRoots();
    for (const v of roots()) this.forceAll(v, true);
    const live = this.liveEdges();
    const changed = [...live.keys()]
      .filter((k) => !edgeEq(live.get(k)!, this.snap!.edges.get(k) ?? new Map()))
      .sort();
    return { stable: changed.length === 0, edges: live, changed };
  }
  /** this round's universe, kept as the next round's snapshot */
  freeze() {
    this.frozenRoots = new Map(this.env.roots);
    this.frozenRegistry = this.env.registry.slice();
  }
  /** run inside a frozen round: what it reports is not this evaluation's */
  muted<T>(f: () => T): T {
    this.env.muted++;
    try {
      return f();
    } finally {
      this.env.muted--;
    }
  }
  /**
   * Evaluate a universe (§7.6, §9.3): `bind` binds every root on a fresh
   * engine; the rounds repeat, each answering `$referrers` from the previous
   * round, until the queried edges are stable — the settled engine is the
   * result. A universe still changing after `ROUNDS` rounds is E5009.
   */
  static evaluate(
    env: Env,
    bind: (eng: Engine) => void,
    roots: () => Iterable<any>,
    track = false,
    incremental = false,
    initial: Engine | null = null,
    sharedPrograms: Programs | null = null,
    tracePerConstraint = false,
  ): Engine {
    let prev: Engine | null = null;
    let edges = new Map<string, Edge>();
    // the queried edges each round have been seen before (rounds are
    // deterministic, so a repeat is a cycle that never settles — report at
    // once, not after the full round budget; §7.6)
    const seen = new Map<string, number>();
    let retained: Engine | null = initial;
    const programs = initial?.programs ?? sharedPrograms ?? (incremental ? new Programs() : null);
    const types = incremental ? RoundCache.typesOf(env) : new Set<string>();
    incremental &&= types.size > 0;
    let cache = incremental ? new RoundCache(types) : null;
    for (let round = 1; ; round++) {
      const reusing = retained !== null;
      const eng: Engine = retained ?? new Engine(env);
      retained = null;
      eng.roundCache = cache;
      eng.revisions = cache && cache.revisions.revision > 0 ? cache.revisions : null;
      eng.programs = programs;
      eng.tracePerConstraint = tracePerConstraint;
      eng.constraintTrace = [];
      // A successful initial phase cannot observe a reference answer: it
      // would defer. Capture dependencies from the settle phase onward. A
      // reused universe can read cached answers even during phase 1.
      eng.track = track || (incremental && reusing);
      eng.prev = prev;
      const mark = env.diagnostics.length;
      bind(eng);
      for (const v of roots()) eng.forceAll(v, false);
      eng.track ||= incremental;
      const r = eng.settle(roots, edges);
      eng.edits?.finish(eng);
      const cycled = !r.stable && seen.has(edgesKey(r.edges));
      if (r.stable || cycled || round === Engine.ROUNDS) {
        if (!r.stable)
          for (const key of r.changed) {
            const [t, m] = key.split('|');
            env.report({
              severity: 'error',
              message: `$referrers(${t}, "${m}") does not stabilize after ${Engine.ROUNDS} rounds`,
              path: edgeDiff(r.edges.get(key)!, eng.snap!.edges.get(key) ?? new Map()),
              code: 'E5009',
            });
          }
        eng.settled = true;
        eng.prev = null;
        return eng;
      }
      // the round is the next one's snapshot; the universe starts over
      seen.set(edgesKey(r.edges), round);
      const snapshot = cache?.advance(eng, r.edges);
      if (snapshot) {
        prev = snapshot;
        edges = r.edges;
        retained = eng;
        continue;
      }
      cache = null;
      incremental = false;
      eng.freeze();
      env.roots.clear();
      env.registry.splice(0);
      env.diagnostics.splice(mark);
      for (const e of eng.constEnvs)
        for (const c of e.consts.values()) {
          c.state = 'unforced';
          delete c.value;
        }
      prev = eng;
      edges = r.edges;
    }
  }

  // ---------- binding / checking ----------
  bind(raw: any, rt: RT, path: Seg[], parent: RecInst | null, sc: Scope): any {
    // raw: lexical-JSON value | PreVal | evaluated value
    if (raw && raw.__expr) {
      // the expression's instance scope is the nearest enclosing instance
      const sc2 = { ...raw.scope, inst: parent ?? raw.scope.inst };
      if (rt.t === 'ref') {
        const place = this.evalPlace(raw.__expr, sc2);
        if (!place) throw new EvalErr('not a place in ref position');
        // reference integrity (§7.5): the place must hold a value
        if (this.resolveSegs(place) === undefined) {
          this.env.report({
            severity: 'error',
            message: `dangling reference ${pathStr(place)}`,
            path: pathStr(path),
            code: 'E6002',
          });
          throw new Taint();
        }
        return { __ref: true, segs: place };
      }
      return this.bind(this.ev(raw.__expr, sc2), rt, path, parent, sc);
    }
    const fail = (msg: string, code?: string): never => {
      const tail = rt.tail;
      if (tail && tail.t === 'inline')
        this.env.report({
          severity: 'error',
          id: rt.name,
          message: tail.template.filter((p: any) => typeof p === 'string').join(''),
          path: pathStr(path),
          code: 'E4001',
        });
      else
        this.env.report({
          severity: 'error',
          message: msg,
          path: pathStr(path),
          code: code ?? 'E4001',
        });
      throw new Taint();
    };
    switch (rt.t) {
      case 'prim': {
        if (rt.name === 'int' && typeof raw === 'bigint') return raw;
        if (rt.name === 'float' && typeof raw === 'number') return raw;
        // interchange leniency (D29): an integer lexeme binds where
        // float is expected iff it is exactly representable in binary64
        if (
          rt.name === 'float' &&
          typeof raw === 'bigint' &&
          BigInt(Number(raw)) === raw &&
          isFinite(Number(raw))
        )
          return Number(raw);
        if (rt.name === 'bool' && typeof raw === 'boolean') return raw;
        if (rt.name === 'string' && typeof raw === 'string') return raw;
        if (rt.name === 'null' && raw === null) return raw;
        return fail(`expected ${rt.name}`);
      }
      case 'lit':
        return valueEq(raw, rt.v) ||
          (typeof rt.v === 'bigint' && typeof raw === 'bigint' && raw === rt.v) ||
          raw === rt.v
          ? raw
          : fail(`expected ${JSON.stringify(String(rt.v))}`);
      case 'range': {
        if (
          rt.base === 'float' &&
          typeof raw === 'bigint' &&
          BigInt(Number(raw)) === raw &&
          isFinite(Number(raw))
        )
          raw = Number(raw); // interchange leniency (D29)
        const ok = rt.base === 'int' ? typeof raw === 'bigint' : typeof raw === 'number';
        if (!ok) return fail(`expected ${rt.base} in range`);
        const hi = rt.excl ? raw < rt.hi : raw <= rt.hi;
        return raw >= rt.lo && hi
          ? raw
          : fail(`out of range ${rt.lo}..${rt.excl ? '<' : ''}${rt.hi}`);
      }
      case 'pattern':
        return typeof raw === 'string' && rt.re.test(raw)
          ? raw
          : fail(`does not match /${rt.src}/`);
      case 'quantity': {
        if (isQ(raw) && raw.dim === rt.dim) return raw;
        if (raw && raw.__jobj) {
          const es = new Map(raw.entries);
          if (es.size === 2 && es.has('value') && es.has('unit')) {
            let u: { key: string; toBase: number };
            try {
              u = this.env.unitInfo(es.get('unit') as string);
            } catch {
              return fail(`unknown unit ${String(es.get('unit'))}`, 'E4073');
            }
            if (u.key !== rt.dim) return fail(`unit of wrong dimension`, 'E4073');
            const num = es.get('value');
            return { __q: true, dim: rt.dim, value: Number(num) * u.toBase };
          }
        }
        return fail('expected quantity');
      }
      case 'ref': {
        if (isRef(raw)) return raw;
        if (typeof raw === 'string') {
          const segs = parsePath(raw, sc.rootName);
          const target = this.resolveCanonical(segs);
          if (target === undefined) return fail(`dangling reference ${raw}`, 'E6002');
          if (!this.memberOf(target, rt.target, sc))
            return fail(`reference target ${raw} does not satisfy expected type`);
          return { __ref: true, segs };
        }
        if (isRec(raw) || isArr(raw) || isMap(raw)) return { __ref: true, segs: raw.path };
        return fail('expected reference path');
      }
      case 'arr': {
        let items: any[];
        if (raw && raw.__pre === 'arr') {
          items = [];
          for (const it of raw.items) {
            if (it.spread) {
              const s = this.deref(this.ev(it.v.__expr, it.v.scope));
              items.push(...this.matArr(s).map((x) => x));
            } else items.push(it.v);
          }
        } else if (Array.isArray(raw)) items = raw;
        else if (isArr(raw)) items = raw.items;
        else return fail('expected array');
        if (rt.lo !== undefined && (items.length < rt.lo || items.length > rt.hi))
          return fail(`array size ${items.length} outside ${rt.lo}..${rt.hi}`);
        const arr: any = { __arr: true, items: [], path };
        items.forEach((it, i) => {
          try {
            arr.items.push(this.bind(it, rt.elem, [...path, i], parent, sc));
          } catch (err) {
            if (err instanceof Taint) arr.items.push(ABSENT);
            else throw err;
          }
        });
        return arr;
      }
      case 'map': {
        const m: any = { __map: true, entries: new Map(), path };
        const es: [string, any][] =
          raw && raw.__jobj
            ? raw.entries
            : raw && raw.__pre === 'obj'
              ? this.entriesOf(raw)
              : isMap(raw)
                ? [...raw.entries.entries()].map(([k, v]: any) => [k, v])
                : isRec(raw)
                  ? this.spreadEntries(raw) // a record binds to a map as its value entries (§3.18)
                  : (null as any);
        if (!es) return fail('expected map');
        for (const [k, v] of es) {
          try {
            this.bind(k, rt.key, path, parent, sc);
          } catch (e) {
            if (e instanceof Taint) continue;
            throw e;
          }
          try {
            m.entries.set(k, this.bind(v, rt.val, [...path, mapKey(k)], parent, sc));
          } catch (e) {
            if (!(e instanceof Taint)) throw e;
          }
        }
        return m;
      }
      case 'union': {
        // record arms discriminate hierarchically (§3.12): the union is
        // flattened to its leaf records (a union arm contributes its own
        // leaves — unions are associative), and the value is routed to a
        // unique leaf, one discriminant member at a time
        if (raw && raw.__expr) raw = this.rawLit(raw); // a literal's entry: its value decides
        const leaves = rt.arms.flatMap(leafRecs);
        if ((raw && raw.__jobj) || (raw && raw.__pre === 'obj') || isRec(raw) || isMap(raw)) {
          if (leaves.length > 0) {
            // the literal values a leaf's member admits, or null when it is not
            // a literal (so cannot discriminate)
            const setOf = (leaf: RT, dn: string): any[] | null => {
              const m = leaf.members.find((x: any) => x.name === dn);
              const t = m?.type;
              return t?.t === 'lit'
                ? [t.v]
                : t?.t === 'union' && t.arms.every((a: RT) => a.t === 'lit')
                  ? t.arms.map((a: any) => a.v)
                  : null;
            };
            // route the value to one leaf: a discriminant the value supplies
            // narrows the candidates; a leaf whose set holds the value stays,
            // and a member the value omits (it has a default) is skipped
            const route = (cands: RT[]): RT | null => {
              if (cands.length <= 1) return cands[0] ?? null;
              const names = cands[0].members
                .map((m: any) => m.name as string)
                .filter((n: string) => cands.every((l) => setOf(l, n) !== null));
              for (const n of names) {
                const mv = this.rawEntry(raw, n);
                if (mv === undefined) continue;
                const lv = this.rawLit(mv);
                const kept = cands.filter((l) => setOf(l, n)!.some((v) => valueEq(lv, v)));
                if (kept.length >= 1 && kept.length < cands.length) {
                  const r = route(kept);
                  if (r) return r;
                }
              }
              return null;
            };
            const leaf = route(leaves);
            if (leaf) return this.bind(raw, leaf, path, parent, sc);
            return fail(`no union arm matches discriminant`);
          }
        }
        for (const arm of rt.arms) {
          if (this.kindMatches(raw, arm)) return this.bind(raw, arm, path, parent, sc);
        }
        return fail('no union arm matches');
      }
      case 'rec':
        return this.bindRecord(raw, rt, path, parent, sc);
      case 'pred': {
        const v = this.bind(raw, rt.base, path, parent, sc);
        for (const p of rt.preds) {
          const fn = this.ev(p, {
            inst: null,
            locals: new Map(),
            rootName: sc.rootName,
            menv: sc.menv,
          });
          let ok: any;
          try {
            ok = this.call(fn, [v], sc);
          } catch {
            ok = false;
          }
          if (ok !== true) return fail(`predicate ${JSON.stringify(exprName(p))} not satisfied`);
        }
        return v;
      }
      case 'isectN': {
        let v: any = raw;
        for (const arm of rt.arms) v = this.bind(raw, arm, path, parent, sc);
        return v;
      }
      case 'any':
        return raw;
    }
    throw new Error(`bind: unhandled ${rt.t}`);
  }
  rawEntry(raw: any, name: string): any {
    if (raw && raw.__jobj) return raw.entries.find(([k]: any) => k === name)?.[1];
    if (raw && raw.__pre === 'obj') return this.entriesOf(raw).find(([k]: any) => k === name)?.[1];
    if (isMap(raw)) return raw.entries.get(name);
    if (isRec(raw)) return raw.slots.has(name) ? this.forceSlot(raw, name) : undefined;
    return undefined;
  }
  rawLit(v: any): any {
    return v && v.__expr ? this.ev(v.__expr, v.scope) : v;
  }
  kindMatches(raw: any, rt: RT): boolean {
    switch (rt.t) {
      case 'prim':
        return (
          (rt.name === 'int' && typeof raw === 'bigint') ||
          (rt.name === 'float' && typeof raw === 'number') ||
          (rt.name === 'bool' && typeof raw === 'boolean') ||
          (rt.name === 'string' && typeof raw === 'string') ||
          (rt.name === 'null' && raw === null)
        );
      case 'lit':
        return valueEq(this.rawLit(raw), rt.v);
      case 'range':
        return rt.base === 'int' ? typeof raw === 'bigint' : typeof raw === 'number';
      case 'pattern':
        return typeof raw === 'string';
      case 'arr':
        return Array.isArray(raw) || (raw && raw.__pre === 'arr') || isArr(raw);
      default:
        return true;
    }
  }
  evalPlace(e: Expr, sc: Scope): Seg[] | null {
    // navigation chain -> place; forgiving: evaluate then take path
    const v = this.evNav(e, sc);
    if (v && v.__segs) return v.__segs;
    if (isRef(v)) return v.segs; // $this / $parent / $root, or a reference read through
    return isRec(v) || isArr(v) || isMap(v) ? v.path : null;
  }
  evNav(e: Expr, sc: Scope): any {
    if (this.programs) return this.programs.nav(e)(this, sc);
    // a conditional in a ref position chooses between places (§7.4):
    // only the taken branch is navigated
    if (e.e === 'if')
      return this.truthy(this.ev(e.c, sc)) ? this.evNav(e.t, sc) : this.evNav(e.f, sc);
    if (e.e === 'paren') return this.evNav(e.x, sc);
    // a step past a missing place (an absent optional member, a key or
    // index that is not there) is still a place: the chain keeps naming
    // the location, and reference integrity (§7.5) judges it when the
    // reference is bound. `?.` is an ordinary step here — a navigation in
    // a ref position denotes the place regardless of maybe-absent steps
    if (e.e === 'member') {
      const x0 = this.evNav(e.x, sc);
      if (x0 && x0.__segs) return { __segs: [...x0.__segs, e.name] };
      const x = this.deref(x0);
      const v = this.access(x, e.name);
      if (v === ABSENT && isRec(x)) return { __segs: [...x.path, e.name] };
      return v;
    }
    if (e.e === 'index') {
      const x0 = this.evNav(e.x, sc);
      const i = this.ev(e.i, sc);
      // past a missing place a string index can only be a map key (bracket
      // access to a dot-spellable member is a compile error, §4.3)
      const seg = typeof i === 'bigint' ? Number(i) : mapKey(i);
      if (x0 && x0.__segs) return { __segs: [...x0.__segs, seg] };
      const x = this.deref(x0);
      if (isArr(x)) return x.items[Number(i)] ?? { __segs: [...x.path, Number(i)] };
      if (isMap(x)) return x.entries.get(i) ?? { __segs: [...x.path, mapKey(i)] };
      if (isRec(x)) {
        const v = this.access(x, i);
        return v === ABSENT ? { __segs: [...x.path, i] } : v;
      }
    }
    return this.ev(e, sc);
  }

  bindRecord(raw: any, rt: RT, path: Seg[], parent: RecInst | null, sc: Scope): RecInst {
    let entries: [string, any][];
    if (raw && raw.__jobj) entries = raw.entries;
    else if (raw && raw.__pre === 'obj') entries = this.entriesOf(raw);
    // a literal no record type claimed became a map; its entries bind like a document's
    else if (isMap(raw)) entries = [...raw.entries.entries()].map(([k, v]: any) => [k, v]);
    else if (isRec(raw)) {
      entries = raw.entryOrder
        .filter((n) => !raw.slots.has(n) || raw.slots.get(n)!.kind !== 'der')
        .map((n) => [n, raw.extras.has(n) ? raw.extras.get(n) : this.forceSlot(raw, n)]);
    } else {
      this.env.report({
        severity: 'error',
        message: 'expected record',
        path: pathStr(path),
        code: 'E4001',
      });
      throw new Taint();
    }

    const previous = this.noReg === 0 ? this.edits?.record(rt, path, parent) : undefined;
    if (previous && this.edits!.unchanged(previous, entries)) {
      this.edits!.activate(this, previous);
      return previous;
    }
    // A literal's undeclared members on an open record are values like any other
    // (§3.11): evaluated and materialized before the instance exists, so a failing
    // one fails the binding and leaves nothing half-bound. A document's are values
    // already and pass through as they are.
    const literalExtras = new Map<string, any>();
    if (rt.open)
      for (const [k, v] of entries) {
        if (!(v && v.__expr) || rt.members.some((m: any) => m.name === k)) continue;
        try {
          literalExtras.set(k, this.matVal(this.ev(v.__expr, v.scope)));
        } catch (e) {
          if (!(e instanceof EvalErr)) throw e;
          // reported where a declared member's failure is: at the member
          this.env.report({
            severity: 'error',
            message: e.message,
            path: pathStr([...path, k]),
            code: (e as any).code,
          });
          throw new Taint();
        }
      }
    const oldSlots = previous?.slots;
    const inst: RecInst = previous ?? {
      __rec: true,
      typeName: rt.name,
      rt,
      path,
      parent,
      slots: new Map(),
      entryOrder: entries.map(([k]) => k),
      extras: new Map(),
    };
    if (previous) {
      inst.slots = new Map();
      inst.entryOrder = entries.map(([k]) => k);
      inst.extras = new Map();
    }
    if (this.noReg === 0) {
      if (this.edits?.active) this.edits.register(this, inst);
      else this.env.registry.push(inst);
    }
    (inst as any).menv = sc.menv; // module scope for asserts/diagnostics
    (inst as any).eng = this;
    const isc0: Scope = { inst, locals: new Map(), rootName: sc.rootName, menv: sc.menv };
    const supplied = new Map(entries);

    const schema = this.programs?.schema(rt, mentionsReferrersLocal);
    const plans =
      schema?.members ?? rt.members.map((m: RT) => ({ member: m, types: m.conj ?? [m.type] }));
    for (const plan of plans) {
      const m = plan.member;
      const has = supplied.has(m.name);
      const types = plan.types;
      const isc: Scope = m.menv ? { ...isc0, menv: m.menv } : isc0;
      const mkCheck = (rawV: any) => () => {
        let v: any;
        for (const ty of types) v = this.bind(rawV, ty, [...path, m.name], inst, isc);
        return v;
      };
      if (m.kind === 'der') {
        // a hidden member (D34) is never part of the value: a document or
        // literal that supplies it is in error — there is nothing to restate
        if (has && m.hidden) {
          this.env.report({
            severity: 'error',
            message: `hidden member ${m.name} supplied`,
            path: pathStr([...path, m.name]),
            code: 'E4006',
          });
          inst.slots.set(m.name, { kind: 'der', hidden: true, state: 'invalid', deferred: false });
          continue;
        }
        const slot: Slot = {
          kind: 'der',
          hidden: m.hidden || undefined,
          state: 'unforced',
          deferred: schema ? plan.deferred : mentionsReferrersLocal(m.expr),
          compute: () => {
            let v: any;
            // a member declared `ref<T>` holds a navigation (§7.4): the
            // expression names a place, and is bound as one
            if (m.type?.t === 'ref')
              v = this.bind({ __expr: m.expr, scope: isc }, m.type, [...path, m.name], inst, isc);
            else {
              v = plan.expression ? plan.expression(this, isc) : this.ev(m.expr, isc);
              if (m.type) v = this.bind(v, m.type, [...path, m.name], inst, isc);
              else if (v && (v.__pre || v.__jobj))
                v = this.materialize(v, [...path, m.name], inst, isc);
            }
            if (has) {
              this.noReg++;
              let restated: any;
              try {
                restated = this.bind(
                  supplied.get(m.name),
                  m.type ?? structuralOf(v),
                  [...path, m.name],
                  inst,
                  isc,
                );
              } finally {
                this.noReg--;
              }
              if (!this.equalValues(v, restated)) {
                this.env.report({
                  severity: 'error',
                  message: `derived member ${m.name} restated with a differing value`,
                  path: pathStr([...path, m.name]),
                  code: 'E4005',
                });
                throw new Taint();
              }
            }
            return v;
          },
        };
        if (slot.deferred) this.deferredSlots.push({ inst, name: m.name });
        inst.slots.set(m.name, slot);
        continue;
      }
      if (has) {
        inst.slots.set(m.name, {
          kind: m.kind,
          state: 'unforced',
          deferred: false,
          compute: mkCheck(supplied.get(m.name)),
        });
      } else if (m.kind === 'dflt') {
        inst.slots.set(m.name, {
          kind: 'dflt',
          state: 'unforced',
          deferred: schema ? plan.deferred : mentionsReferrersLocal(m.dflt),
          compute: () => {
            if (m.type?.t === 'ref' && !m.conj)
              return this.bind(
                { __expr: m.dflt, scope: isc },
                m.type,
                [...path, m.name],
                inst,
                isc,
              );
            const v = plan.fallback ? plan.fallback(this, isc) : this.ev(m.dflt, isc);
            let out: any;
            for (const ty of types) out = this.bind(v, ty, [...path, m.name], inst, isc);
            return out;
          },
        });
      } else if (m.kind === 'opt') {
        inst.slots.set(m.name, { kind: 'opt', state: 'absent', deferred: false });
      } else {
        inst.slots.set(m.name, { kind: 'req', state: 'invalid', deferred: false });
        this.env.report({
          severity: 'error',
          message: `required member ${m.name} missing`,
          path: pathStr([...path, m.name]),
          code: 'E4002',
        });
      }
    }
    for (const [k, v] of entries) {
      if (schema ? schema.names.has(k) : rt.members.some((m: any) => m.name === k)) continue;
      if (rt.open) inst.extras.set(k, literalExtras.has(k) ? literalExtras.get(k) : v);
      else
        this.env.report({
          severity: 'error',
          message: `undeclared member ${k} on closed record${rt.name ? ' ' + rt.name : ''}`,
          path: pathStr([...path, k]),
          code: 'E4003',
        });
    }
    if (this.noReg === 0) this.edits?.bound(this, inst, entries, oldSlots);
    return inst;
  }
  materialize(v: any, path: Seg[], parent: RecInst | null, sc: Scope): any {
    // untyped structural value (rare: derived without annotation producing structure)
    if (v && v.__pre === 'arr') {
      // collect the flat items iteratively: a leading (or any) spread of an
      // unmaterialized array is walked with an explicit stack, not host
      // recursion, so a fold-with-spread chain of any depth flattens without
      // exhausting the stack (§4.2, §9.4)
      const raw: any[] = [];
      const stack: { items: any[]; i: number }[] = [{ items: v.items, i: 0 }];
      while (stack.length) {
        const top = stack[stack.length - 1];
        if (top.i >= top.items.length) {
          stack.pop();
          continue;
        }
        const it = top.items[top.i++];
        const x = it.v.__expr ? this.ev(it.v.__expr, it.v.scope) : it.v;
        if (it.spread) {
          const d = this.deref(x);
          if (d && d.__pre === 'arr') stack.push({ items: d.items, i: 0 });
          else for (const y of this.matArr(d)) raw.push(y); // a materialized array: its items (bounded)
        } else raw.push(x);
      }
      return {
        __arr: true,
        items: raw.map((y, i) => this.materialize(y, [...path, i], parent, sc)),
        path,
      };
    }
    if (v && v.__pre === 'obj') {
      const m: any = { __map: true, entries: new Map(), path };
      for (const [k, pv] of this.entriesOf(v))
        m.entries.set(
          k,
          this.materialize(
            pv.__expr ? this.ev(pv.__expr, pv.scope) : pv,
            [...path, mapKey(k)],
            parent,
            sc,
          ),
        );
      return m;
    }
    return v;
  }

  forceState(inst: RecInst, name: string): string {
    this.forceSlotSafe(inst, name);
    return inst.slots.get(name)!.state;
  }
  forceSlotSafe(inst: RecInst, name: string) {
    try {
      this.forceSlot(inst, name);
    } catch (e) {
      if (!(e instanceof Taint) && !(e instanceof DeferSig)) throw e;
    }
  }
  // the cycle as the dependency graph records it: the slots forced between
  // the re-entered one and now, each shown by its member, closing the loop
  cyclePath(key: string): string {
    const from = this.computing.indexOf(key);
    const chain = (from < 0 ? [key] : this.computing.slice(from)).map(memberOfKey);
    chain.push(memberOfKey(key));
    return chain.join(' -> ');
  }
  forceSlot(inst: RecInst, name: string): any {
    const owner: Engine = (inst as any).eng;
    if (owner && owner !== this) {
      this.record(`snapshot:${Engine.slotKey(inst, name)}`);
      if (this.roundCache && owner !== this.prev) this.record('round:nested');
      return owner.muted(() => owner.forceSlot(inst, name));
    } // a frozen round's
    const s = inst.slots.get(name);
    if (!s) throw new EvalErr(`no member ${name}`);
    if (this.snapshotValue && s.state === 'ok') return this.snapshotValue(s.value);
    if (!this.track || this.computing.length === 0) {
      if (s.state === 'ok')
        return this.roundCache ? this.roundCache.value(s.value, this.prev) : s.value;
      if (s.state === 'absent') {
        this.edits?.absent(Engine.slotKey(inst, name));
        return ABSENT;
      }
      if (s.state === 'invalid') throw new Taint();
    }
    const key = Engine.slotKey(inst, name);
    this.record(key);
    if (s.state === 'ok')
      return this.roundCache ? this.roundCache.value(s.value, this.prev) : s.value;
    if (s.state === 'absent') {
      this.edits?.absent(Engine.slotKey(inst, name));
      return ABSENT;
    }
    if (s.state === 'invalid') throw new Taint();
    if (s.state === 'deferred') {
      if (this.phase < 2) throw new DeferSig(); // known to wait for phase 2: not attempted again
      s.state = 'unforced';
    }
    if (s.state === 'forcing') {
      // re-entered from inside an edge computation it was waiting on: the
      // candidate reading it is unanswerable in this round, not a cycle
      const base = this.edgeBases[this.edgeBases.length - 1];
      if (base !== undefined && this.computing.indexOf(key) < base) throw new DeferSig();
      this.env.report({
        severity: 'error',
        message: `dependency cycle: ${this.cyclePath(key)}`,
        path: pathStr([...inst.path, name]),
        code: 'E5007',
      });
      s.state = 'invalid';
      throw new Taint();
    }
    s.state = 'forcing';
    this.slotsByKey.set(key, { inst, name });
    try {
      const produce = () => {
        if (this.edits) this.edits.slotComputes++;
        return s.compute!();
      };
      const v = this.step(key, () =>
        this.edits?.active
          ? this.edits.compute(this, key, produce)
          : this.revisions
            ? this.revisions.compute(this, key, produce)
            : produce(),
      );
      s.state = 'ok';
      s.value = v;
      return v;
    } catch (e) {
      if (e instanceof DeferSig) {
        s.state = 'deferred'; // retry in phase 2
        this.deferredSlots.push({ inst, name });
        throw e;
      }
      if (s.state === 'forcing') s.state = 'invalid';
      if (e instanceof EvalErr) {
        this.env.report({
          severity: 'error',
          message: e.message,
          path: pathStr([...inst.path, name]),
          code: (e as any).code,
          ...((inst as any).__qeng && (e.code === 'E6002' || e.code === 'E4005')
            ? { by: key }
            : {}),
        });
        throw new Taint();
      }
      throw e;
    }
  }
  forceConst(name: string, rootName: string): any {
    return this.forceConstIn(this.env, name, rootName);
  }
  forceConstIn(env: Env, name: string, rootName: string): any {
    this.constEnvs.add(env);
    const key =
      this.roundCache || this.track ? `const:${[...this.constEnvs].indexOf(env)}|${name}` : null;
    if (key) this.record(key);
    const c = env.consts.get(name)!;
    if (c.state === 'ok') {
      this.edits?.activate(this, c.value);
      return c.value;
    }
    const produce = () => {
      c.state = 'ok';
      const sc = { inst: null, locals: new Map(), rootName, menv: env };
      c.value = this.ev(c.expr, sc);
      if (c.value && (c.value.__pre || c.value.__jobj)) {
        // an annotated const binds against its declared type (sibling
        // references inside the literal need the record scope chain)
        if (c.type) c.value = this.bind(c.value, env.resolve(c.type), [name], null, sc);
        else c.value = this.materialize(c.value, [name], null, sc);
      }
      return c.value;
    };
    const v = key
      ? this.step(key, () =>
          this.edits?.active ? this.edits.compute(this, key, produce) : produce(),
        )
      : produce();
    c.state = 'ok';
    c.value = v;
    return v;
  }

  // ---------- driving ----------
  forceAll(v: any, _deferredToo: boolean) {
    if (isRec(v)) {
      if (this.roundCache?.cleanRecords.has(v)) return;
      for (const [n, s] of v.slots) {
        this.forceSlotSafe(v, n);
        if (s.state === 'ok') this.forceAll(s.value, _deferredToo);
      }
    } else if (isArr(v)) v.items.forEach((x: any) => this.forceAll(x, _deferredToo));
    else if (isMap(v)) [...v.entries.values()].forEach((x: any) => this.forceAll(x, _deferredToo));
  }
  validateAll(rootName: string) {
    for (const inst of this.env.registry) this.validateInst(inst, rootName);
  }
  validateInst(inst: RecInst, rootName: string) {
    if (this.tracePerConstraint) {
      this.runAssertsTraced(inst, inst.rt.asserts, rootName, new Set(), false);
      return;
    }
    this.step(`assert:${pathStr(inst.path)}`, () =>
      this.runAsserts(inst, inst.rt.asserts, rootName),
    );
  }
  /** reset a computed slot so that it is computed again (dependency tracking) */
  resetSlot(key: string): boolean {
    const s = this.slotsByKey.get(key);
    const slot = s?.inst.slots.get(s.name);
    if (!slot || !slot.compute) return false;
    if (slot.state === 'ok' || slot.state === 'invalid') {
      slot.state = 'unforced';
      delete slot.value;
    }
    return true;
  }
  private assertSeverity(inst: RecInst, a: any): 'error' | 'warn' | 'info' {
    if (!a.tail) return 'error';
    if (a.tail.t === 'inline') return a.tail.severity as 'error' | 'warn' | 'info';
    const d =
      ((inst as any).menv as Env | undefined)?.diags.get(a.tail.name) ??
      this.env.diags.get(a.tail.name);
    return (d?.severity as 'error' | 'warn' | 'info') ?? 'error';
  }
  private reportFailedAssert(inst: RecInst, a: any, sc: Scope, rootName: string) {
    const id = `${a.origin ?? inst.typeName}.${a.name}`;
    if (!a.tail) {
      this.env.report({
        severity: 'error',
        id,
        message: `assert ${a.name} failed`,
        path: pathStr(inst.path),
        code: 'E6001',
      });
      return;
    }
    if (a.tail.t === 'inline') {
      let msg = '';
      for (const p of a.tail.template)
        msg += typeof p === 'string' ? p : this.toStr(this.ev(p, sc));
      this.env.report({
        severity: a.tail.severity,
        id,
        message: msg,
        path: pathStr(inst.path),
        code:
          a.tail.severity === 'error' ? 'E6001' : a.tail.severity === 'warn' ? 'W6001' : 'I6001',
      });
      return;
    }
    const d =
      ((inst as any).menv as Env | undefined)?.diags.get(a.tail.name) ??
      this.env.diags.get(a.tail.name)!;
    const args = a.tail.args.map((x: Expr) => this.ev(x, sc));
    const psc: Scope = {
      inst: null,
      locals: new Map(d.params.map((p: any, i: number) => [p.name, args[i]])),
      rootName,
      menv: (inst as any).menv,
    };
    let msg = '';
    for (const p of d.template) msg += typeof p === 'string' ? p : this.toStr(this.ev(p, psc));
    this.env.report({
      severity: d.severity,
      id,
      message: msg,
      path: pathStr(inst.path),
      code: d.severity === 'error' ? 'E6001' : d.severity === 'warn' ? 'W6001' : 'I6001',
    });
  }
  private whenInnerAsserts(a: any): any[] {
    return a.body.map((b: any) =>
      b.m === 'assert'
        ? {
            kind: 'assert',
            name: b.name,
            cond: b.cond,
            tail: b.tail,
            origin: a.origin,
            menv: a.menv,
          }
        : { kind: 'when', cond: b.cond, body: b.body, origin: a.origin, menv: a.menv },
    );
  }
  runAsserts(inst: RecInst, asserts: any[], rootName: string) {
    const sc0: Scope = { inst, locals: new Map(), rootName, menv: (inst as any).menv };
    for (const a of asserts) {
      const sc: Scope = a.menv ? { ...sc0, menv: a.menv } : sc0;
      if (a.kind === 'when') {
        let cond: any;
        try {
          cond = this.ev(a.cond, sc);
        } catch (e) {
          if (e instanceof Taint || e instanceof EvalErr) continue;
          throw e;
        }
        if (cond === true) this.runAsserts(inst, this.whenInnerAsserts(a), rootName);
        continue;
      }
      let ok: any;
      try {
        ok = this.ev(a.cond, sc);
      } catch (e) {
        if (e instanceof Taint) continue;
        if (e instanceof EvalErr) {
          this.env.report({
            severity: 'error',
            message: `${a.name}: ${e.message}`,
            path: pathStr(inst.path),
            code: (e as any).code,
          });
          continue;
        }
        throw e;
      }
      if (ok === true) continue;
      this.reportFailedAssert(inst, a, sc, rootName);
    }
  }
  private runAssertsTraced(
    inst: RecInst,
    asserts: any[],
    rootName: string,
    guardReads: Set<string>,
    skipped: boolean,
  ) {
    const sc0: Scope = { inst, locals: new Map(), rootName, menv: (inst as any).menv };
    const instPath = pathStr(inst.path);
    for (const a of asserts) {
      const sc: Scope = a.menv ? { ...sc0, menv: a.menv } : sc0;
      if (a.kind === 'when') {
        if (skipped) {
          this.runAssertsTraced(inst, this.whenInnerAsserts(a), rootName, guardReads, true);
          continue;
        }
        const tempKey = `__when__${++this.whenSeq}`;
        let cond = false;
        this.step(tempKey, () => {
          try {
            cond = this.ev(a.cond, sc) === true;
          } catch (e) {
            if (!(e instanceof Taint) && !(e instanceof EvalErr)) throw e;
            cond = false;
          }
        });
        const nextGuards = new Set(guardReads);
        for (const r of this.reads.get(tempKey) ?? []) nextGuards.add(r);
        this.reads.delete(tempKey);
        this.runAssertsTraced(inst, this.whenInnerAsserts(a), rootName, nextGuards, !cond);
        continue;
      }
      const stepKey = `assert:${instPath}#${a.name}`;
      const severity = this.assertSeverity(inst, a);
      if (skipped) {
        if (this.track) this.reads.set(stepKey, new Set(guardReads));
        this.constraintTrace.push({
          id: stepKey,
          instance: instPath,
          type: inst.typeName,
          name: a.name,
          severity,
          status: 'skipped',
          reads: [...guardReads].sort(),
        });
        continue;
      }
      let status: 'passed' | 'failed' | 'skipped' = 'passed';
      this.step(stepKey, () => {
        for (const g of guardReads) this.record(g);
        let ok: any;
        try {
          ok = this.ev(a.cond, sc);
        } catch (e) {
          if (e instanceof Taint) {
            status = 'skipped';
            return;
          }
          if (e instanceof EvalErr) {
            status = 'failed';
            this.env.report({
              severity: 'error',
              message: `${a.name}: ${e.message}`,
              path: instPath,
              code: (e as any).code,
            });
            return;
          }
          throw e;
        }
        if (ok === true) {
          status = 'passed';
          return;
        }
        status = 'failed';
        this.reportFailedAssert(inst, a, sc, rootName);
      });
      this.constraintTrace.push({
        id: stepKey,
        instance: instPath,
        type: inst.typeName,
        name: a.name,
        severity,
        status,
        reads: [...(this.reads.get(stepKey) ?? [])].sort(),
      });
    }
  }

  // ---------- serialization ----------
  // canonical JSON of a value (§10.4, D29): derived members included,
  // hidden never; `settableOnly` is the tool option D29 provides — the
  // settable projection (required, optional, defaulted members) that a
  // document for the same type would carry
  serialize(v: any, rootName: string, settableOnly = false): string {
    const fmtF = (n: number) => {
      const s = String(n);
      return /[.eE]/.test(s) ? s : s + '.0';
    };
    const go = (x: any): string | undefined => {
      // absent members and function values (closures, natives, std refs) are not data
      if (x === ABSENT || (x && (x.__clo === true || x.__nat || x.__std))) return undefined;
      if (x === null) return 'null';
      if (typeof x === 'boolean') return String(x);
      if (typeof x === 'bigint') return x.toString();
      if (typeof x === 'number') return fmtF(x);
      if (typeof x === 'string') return JSON.stringify(x);
      if (isQ(x))
        return `{"value":${fmtF(x.value)},"unit":${JSON.stringify(this.env.baseUnitOf.get(x.dim) ?? x.dim)}}`;
      if (isRef(x)) return JSON.stringify(pathStr(x.segs, rootName));
      if (isArr(x))
        return `[${x.items
          .map(go)
          .filter((s: any) => s !== undefined)
          .join(',')}]`;
      if (isMap(x))
        return `{${[...x.entries.entries()]
          .map(([k, v]: any) => `${JSON.stringify(k)}:${go(v)}`)
          .filter((s: any) => !s.endsWith(':undefined'))
          .join(',')}}`;
      if (isRec(x)) {
        const parts: string[] = [];
        const done = new Set<string>();
        for (const n of x.entryOrder) {
          done.add(n);
          if (x.extras.has(n)) {
            parts.push(`${JSON.stringify(n)}:${rawJson(x.extras.get(n), (v) => go(v) ?? 'null')}`);
            continue;
          }
          const s = x.slots.get(n);
          if (!s || s.state === 'invalid' || s.state === 'absent') continue;
          if (s.kind === 'der') continue; // derived appended below in decl order
          const g = go(s.value);
          if (g !== undefined) parts.push(`${JSON.stringify(n)}:${g}`);
        }
        for (const m of x.rt.members) {
          if (done.has(m.name) && m.kind !== 'der') continue;
          if (settableOnly && m.kind === 'der') continue;
          const s = x.slots.get(m.name);
          if (
            !s ||
            s.hidden ||
            s.state === 'invalid' ||
            s.state === 'absent' ||
            s.state === 'unforced' ||
            s.state === 'deferred'
          )
            continue;
          const g = go(s.value);
          if (g !== undefined) parts.push(`${JSON.stringify(m.name)}:${g}`);
        }
        return `{${parts.join(',')}}`;
      }
      throw new Error('serialize: unexpected value');
    };
    return go(v)!;
  }
}

// Raw documents retain every position. A value that is not a document's (a
// literal's extra member, evaluated when its record was bound) is emitted as the
// value it is; one with nothing to emit holds its position as null.
function rawJson(v: any, other: (v: any) => string): string {
  if (v === null) return 'null';
  if (typeof v === 'boolean') return String(v);
  if (typeof v === 'bigint') return v.toString();
  if (typeof v === 'number') {
    const s = String(v);
    return /[.eE]/.test(s) ? s : s + '.0';
  }
  if (typeof v === 'string') return JSON.stringify(v);
  if (Array.isArray(v)) return `[${v.map((x) => rawJson(x, other)).join(',')}]`;
  if (v && v.__jobj)
    return `{${v.entries
      .map(([k, x]: any) => `${JSON.stringify(k)}:${rawJson(x, other)}`)
      .join(',')}}`;
  return other(v);
}

function exprName(e: any): string {
  if (e?.e === 'name') return e.name;
  if (e?.e === 'call') return exprName(e.fn);
  return '<predicate>';
}
// the trailing member of a slot key (`r.ports["a"].sel$` -> `sel$`)
function memberOfKey(key: string): string {
  const m = key.match(/\.([A-Za-z_$][\w$]*)$|\["([^"]*)"\]$/);
  return m ? (m[1] ?? m[2]) : key;
}
// whether an expression mentions `$referrers` — a property of the AST node,
// memoized so a member's expression is walked once, not once per instance (F21)
const referrersMemo = new WeakMap<object, boolean>();
function mentionsReferrersLocal(e: any): boolean {
  if (!e || typeof e !== 'object') return false;
  const hit = referrersMemo.get(e);
  if (hit !== undefined) return hit;
  const r =
    e.e === 'referrers' ||
    Object.values(e).some((v) =>
      Array.isArray(v) ? v.some(mentionsReferrersLocal) : mentionsReferrersLocal(v),
    );
  referrersMemo.set(e, r);
  return r;
}
function structuralOf(v: any): RT {
  // shape-of-computed type for restating unannotated derived members
  if (typeof v === 'bigint') return { t: 'prim', name: 'int' };
  if (typeof v === 'number') return { t: 'prim', name: 'float' };
  if (typeof v === 'string') return { t: 'prim', name: 'string' };
  if (typeof v === 'boolean') return { t: 'prim', name: 'bool' };
  if (v === null) return { t: 'prim', name: 'null' };
  if (isRef(v)) return { t: 'ref', target: { t: 'any' } };
  if (isArr(v)) return { t: 'arr', elem: v.items.length ? structuralOf(v.items[0]) : { t: 'any' } };
  if (isQ(v)) return { t: 'quantity', dim: v.dim };
  return { t: 'any' };
}
