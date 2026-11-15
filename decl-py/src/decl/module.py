"""Module loading, linking, and universe evaluation — port of module.ts
(§8.1—8.5, §8.8): files are modules, the import graph is acyclic, exports
are explicit; packages (§8.6—8.7) plug in through the resolver hook."""

from __future__ import annotations

import os
from typing import Any

from .engine import Engine
from .semantics import Env, Scope, sort_diags


class Module:
    """In-memory or file-backed linked Decl module."""

    __slots__ = ("decls", "env", "exports", "path")

    def __init__(self, path: str, decls: list[Any], env: Env):
        self.path, self.decls, self.env = path, decls, env
        self.exports: dict[str, Any] = {}


def _init_module(id_str: str, decls: list[Any], report: Any) -> Module:
    env = Env()
    env.load(decls)
    for n in env.duplicates:
        report("E3001", f"duplicate name {n} in {id_str}")
    return Module(id_str, decls, env)


def _wire_module(mod: Module, targets: dict[str, Module], report: Any) -> None:
    def taken(n: str) -> bool:
        e = mod.env
        return (
            n in e.type_asts
            or n in e.consts
            or n in e.funcs
            or n in e.diags
            or n in e.inputs
            or any(o["name"] == n for o in e.outputs)
            or n in e.imports
            or n in e.namespaces
        )

    for d in mod.decls:
        if d["d"] == "import":
            tm = targets.get(d["from"])
            if tm is None:
                continue
            if d.get("ns") is not None:
                if taken(d["ns"]):
                    report(
                        "E3006",
                        f"import {d['ns']} collides with an existing binding in {mod.path}",
                    )
                    continue
                mod.env.namespaces[d["ns"]] = {"env": tm.env, "exports": tm.exports}
                continue
            for it in d["names"]:
                local = it.get("as") or it["name"]
                ex = tm.exports.get(it["name"])
                if ex is None:
                    report("E3005", f"{tm.path} does not export {it['name']}")
                    continue
                if taken(local):
                    report(
                        "E3006",
                        f"import {local} collides with an existing binding in {mod.path}",
                    )
                    continue
                mod.env.imports[local] = ex
        elif d["d"] == "re_export":
            tm = targets.get(d["from"])
            if tm is None:
                continue
            for it in d["names"]:
                ex = tm.exports.get(it["name"])
                if ex is None:
                    report("E3005", f"{tm.path} does not export {it['name']}")
                    continue
                mod.exports[it.get("as") or it["name"]] = ex
    for d in mod.decls:
        name = d.get("name")
        if not d.get("exported") or not isinstance(name, str):
            continue
        if d["d"] in ("unit", "dimension", "import", "re_export"):
            continue
        mod.exports[name] = {"env": mod.env, "name": name}


def link_modules(units: list[dict[str, Any]], entry_id: str) -> dict[str, Any]:
    """Pure in-memory linking of module units without filesystem I/O."""
    diags: list[Any] = []

    def report(code: str, message: str, loc: Any = None) -> None:
        d: dict[str, Any] = {"severity": "error", "code": code, "message": message, "path": ""}
        if loc is not None:
            d["loc"] = loc
        diags.append(d)

    by_id: dict[str, list[Any]] = {}
    for u in units:
        uid = u["id"]
        if uid in by_id:
            report("E3001", f"duplicate module {uid}")
        else:
            by_id[uid] = u["decls"]

    modules: dict[str, Module] = {}
    order: list[Module] = []
    visiting: list[str] = []

    def visit(uid: str) -> Module | None:
        if uid in modules:
            return modules[uid]
        if uid in visiting:
            ci = visiting.index(uid)
            report("E3007", "module import cycle: " + " -> ".join([*visiting[ci:], uid]))
            return None
        decls = by_id.get(uid)
        if decls is None:
            report("E3004", f"module not found: {uid}")
            return None
        mod = _init_module(uid, decls, report)
        visiting.append(uid)
        targets: dict[str, Module] = {}
        for d in decls:
            if d["d"] not in ("import", "re_export"):
                continue
            tm = visit(d["from"])
            if tm is not None:
                targets[d["from"]] = tm
        visiting.pop()
        modules[uid] = mod
        _wire_module(mod, targets, report)
        order.append(mod)
        return mod

    entry = visit(entry_id)
    if entry is not None:
        _link_universe(order, entry, report)
    return {"modules": order, "entry": entry, "diags": diags}


def load_modules(
    entry_path: str, source_override: dict[str, Any] | None = None, resolve_package: Any = None
) -> dict[str, Any]:
    """Load the module graph from `entry_path`. `source_override` maps
    absolute paths to buffer contents (editors); `resolve_package(spec,
    from_dir)` maps a package specifier to a path or to a `{code, message}`
    diagnostic (packages, §8.6)."""
    diags: list[Any] = []

    def report(code: str, message: str, loc: Any = None) -> None:
        d: dict[str, Any] = {"severity": "error", "code": code, "message": message, "path": ""}
        if loc is not None:
            d["loc"] = loc
        diags.append(d)

    modules: dict[str, Any] = {}
    order: list[Any] = []
    visiting: list[Any] = []

    def resolve_spec(spec: str, from_dir: str) -> str | None:
        if spec.startswith("./") or spec.startswith("../"):
            return os.path.normpath(os.path.join(from_dir, spec))
        if resolve_package is None:
            report("E3010", f'package import "{spec}" outside a package (no manifest)')
            return None
        r = resolve_package(spec, from_dir)
        if isinstance(r, str):
            return r
        report(r["code"], r["message"])
        return None

    def load(path: str) -> Module | None:
        abs_ = os.path.abspath(path)
        if abs_ in modules:
            return modules[abs_]
        if abs_ in visiting:
            ci = visiting.index(abs_)
            report("E3007", "module import cycle: " + " -> ".join([*visiting[ci:], abs_]))
            return None
        if source_override and abs_ in source_override:
            src = source_override[abs_]
        else:
            try:
                with open(abs_, encoding="utf-8") as f:
                    src = f.read()
            except OSError:
                report("E3004", f"module not found: {abs_}")
                return None
        from .parse import parse_source

        parsed = parse_source(src)
        if parsed["errors"]:
            e = parsed["errors"][0]
            report(
                "E2001",
                f"{abs_}: {len(parsed['errors'])} parse error(s)",
                {"sl": e["row"], "sc": e["col"], "el": e["row"], "ec": e["col"] + 1},
            )
            return None
        decls = parsed["decls"]
        mod = _init_module(abs_, decls, report)
        visiting.append(abs_)
        targets: dict[str, Any] = {}
        for d in decls:
            if d["d"] not in ("import", "re_export"):
                continue
            target = resolve_spec(d["from"], os.path.dirname(abs_))
            if target is None:
                continue
            tm = load(target)
            if tm is not None:
                targets[d["from"]] = tm
        visiting.pop()
        modules[abs_] = mod
        _wire_module(mod, targets, report)
        order.append(mod)
        return mod

    entry = load(entry_path)
    if entry is not None:
        _link_universe(order, entry, report)
    return {"modules": order, "entry": entry, "diags": diags}


def _link_universe(mods: list[Any], entry: Module, report: Any) -> None:
    root_owners: dict[str, Any] = {}
    for m in mods:
        for d in m.decls:
            if d["d"] in ("output", "input"):
                prev = root_owners.get(d["name"])
                if prev is not None and prev != m.path:
                    report("E3018", f"root {d['name']} declared in both {prev} and {m.path}")
                root_owners[d["name"]] = m.path
    for m in mods:
        for d in m.decls:
            if not d.get("exported"):
                continue
            if d["d"] == "dimension":
                for m2 in mods:
                    if m2 is m:
                        continue
                    if d["name"] in m2.env.dim_decls and not any(
                        x["d"] == "dimension" and x["name"] == d["name"] for x in m2.decls
                    ):
                        continue
                    if d["name"] in m2.env.dim_decls:
                        report("E3001", f"dimension {d['name']} redeclared across modules")
                    else:
                        m2.env.dim_decls[d["name"]] = {"terms": d.get("terms")}
            elif d["d"] == "unit":
                for m2 in mods:
                    if m2 is m:
                        continue
                    if d["name"] in m2.env.unit_decls and not any(
                        x["d"] == "unit" and x["name"] == d["name"] for x in m2.decls
                    ):
                        continue
                    if d["name"] in m2.env.unit_decls:
                        report("E4073", f"unit {d['name']} redeclared across modules")
                    else:
                        m2.env.unit_decls[d["name"]] = {
                            "dim": d.get("dim"),
                            "factor": d.get("factor"),
                            "base": d.get("base"),
                        }
    for m in mods:
        if m is entry:
            continue
        m.env.registry = entry.env.registry
        m.env.roots = entry.env.roots
        m.env.diagnostics = entry.env.diagnostics


def run_universe(
    mods: list[Any],
    entry: Module,
    binds: list[Any] | None = None,
    track: bool = False,
    trace_per_constraint: bool = False,
    programs: Any = None,
) -> dict[str, Any]:
    # the query engine, when selected, evaluates the universe in place of the
    # tree walker (qengine/DESIGN.md); an unhandled form falls back to the tree
    # walker (a hard error under strict mode), clearing the partial round first
    from .pipeline import strict_qengine, use_qengine
    from .qengine.qeval import BoundSpec, Unsupported, qevaluate_universe

    if not track and not trace_per_constraint and use_qengine():
        m_envs = [m.env for m in mods]
        bspecs = [
            BoundSpec(b["input"], b["raw"], (b.get("module") or entry).env) for b in (binds or [])
        ]
        try:
            # The caller renders the selected roots; do not build discarded JSON.
            report, eng = qevaluate_universe(
                m_envs, entry.env, bspecs, False, programs_override=programs
            )
            return {"eng": eng, "diags": report.diagnostics}
        except Unsupported as u:
            if strict_qengine():
                raise RuntimeError(f"DECL_QENGINE_STRICT: unhandled form: {u.what}") from None
            entry.env.roots.clear()
            entry.env.registry.clear()
            entry.env.diagnostics.clear()
            # Cached constants may own records from the discarded registry.
            # Recompute them in the fresh universe so they are validated.
            for m in mods:
                for c in m.env.consts.values():
                    c["state"] = "unforced"
                    c.pop("value", None)

    def bind(eng: Engine) -> None:
        for m in mods:
            menv = m.env
            menv.const_eval = (lambda e_: lambda n: eng.force_const_in(e_, n, ""))(menv)
            menv.expr_eval = (lambda e_: lambda x: eng.ev(x, Scope(None, {}, "", e_)))(menv)
        # bound documents first: an output may read an input (§5.5), and a
        # bound input is a root of the universe (§9.2); unbound inputs with a
        # fallback bind on first demand (§9.4)
        for b in binds or []:
            m = b.get("module") or entry
            decl = m.env.inputs[b["input"]]
            sc = Scope(None, {}, b["input"], m.env)
            eng.bind_root(b["input"], b["raw"], m.env.resolve(decl["type"]), sc, False)
        for m in mods:
            for o in m.env.outputs:
                sc = Scope(None, {}, o["name"], m.env)
                eng.bind_root(o["name"], o["expr"], m.env.resolve(o["type"]), sc, True)

    eng = Engine.evaluate(
        entry.env,
        bind,
        track=track or trace_per_constraint,
        programs_override=programs,
        trace_per_constraint=trace_per_constraint,
    )
    eng.validate_all("")
    # §6.7: evaluation- and validation-time diagnostics in (path, id) order
    entry.env.diagnostics[:] = sort_diags(entry.env.diagnostics)
    return {"eng": eng, "diags": entry.env.diagnostics}
