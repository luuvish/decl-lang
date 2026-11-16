"""The `decl` command line: check / evaluate / validate / fmt.
Output formats match the reference `decl` CLI byte for byte so the
three implementations can be diffed (tests/parity/differential.py)."""

from __future__ import annotations

import json
import os
import re
import sys
import threading
from collections.abc import Callable
from typing import Any

from .checker import check_module
from .conformance import judge_corpus
from .fmt import format_source
from .module import load_modules, run_universe
from .package import open_package_universe, verify_lock
from .render import (
    Emission,
    Form,
    RenderError,
    absolute,
    declared_form,
    emit_root,
    layout,
    resolve_in,
)
from .semantics import JObj, json_str, read_json
from .yaml import YamlError, is_yaml_path, read_yaml, to_json


def _diag_json(file: str, d: dict[str, Any]) -> dict[str, Any]:
    """one diagnostic in the report's field order (§12.2): file, code, id,
    severity, message, path — absent fields omitted, so every implementation
    emits the same bytes"""
    o: dict[str, Any] = {"file": file}
    if d.get("code"):
        o["code"] = d["code"]
    if d.get("id"):
        o["id"] = d["id"]
    o["severity"] = d["severity"]
    o["message"] = d["message"]
    o["path"] = d.get("path", "")
    loc = d.get("loc")
    if loc:  # §12.2: a source span, 1-based, for compile-time diagnostics
        o["location"] = {"file": file, "line": loc["sl"] + 1, "col": loc["sc"] + 1}
    return o


def _dumps(v: Any) -> str:
    return json.dumps(v, ensure_ascii=False, separators=(",", ":"), default=str)


def _print_diag(file: str, d: dict[str, Any], collected: Any, json_mode: bool) -> None:
    if json_mode:
        collected.append(_diag_json(file, d))
        return
    code = f" [{d['code']}]" if d.get("code") else ""
    id_ = f" {d['id']}" if d.get("id") else ""
    at = f" at {d['path']}" if d.get("path") else ""
    loc = d.get("loc")
    where = f"{file}:{loc['sl'] + 1}:{loc['sc'] + 1}" if loc else file
    print(f"{where}: {d['severity']}{code}{id_}{at}: {d['message']}", file=sys.stderr)


def open_universe(file: str) -> dict[str, Any]:
    """The module graph of an entry file inside its package universe
    (manifest and lock diagnostics first), as the reference CLI opens it."""
    abs_ = os.path.abspath(file)
    pkg = open_package_universe(abs_)
    pre = (pkg["diags"] + verify_lock(pkg)) if pkg else []
    r = load_modules(abs_, None, pkg["resolver"] if pkg else None)
    return {"modules": r["modules"], "entry": r["entry"], "diags": pre + r["diags"]}


class CliError(Exception):
    """A fatal command-line error: the message goes to stderr as-is and the
    process exits with `status` (2 for a usage error, 1 for a missing root);
    `diagnostics` are the ones already produced before it."""

    def __init__(self, message: str, status: int, diagnostics: list[Any] | None = None):
        super().__init__(message)
        self.status = status
        self.diagnostics: list[Any] = list(diagnostics or [])


def input_binds(modules: list[Any], specs: list[str]) -> list[Any]:
    """The documents named by --input, each bound to the module that declares
    its input (§10): `name=doc.json`. A usage error (bad spec, unknown input)
    is a CliError with status 2; a document that cannot be read or is not
    well-formed JSON is a CliError carrying one E6004 diagnostic (status 1)."""

    def doc_error(name: str, message: str) -> CliError:
        return CliError(
            "", 1, [{"severity": "error", "code": "E6004", "message": message, "path": name}]
        )

    binds: list[Any] = []
    for spec in specs:
        eq = spec.find("=")
        if eq < 0:
            raise CliError(f"--input expects name=doc.json, got {spec}", 2)
        name, file = spec[:eq], spec[eq + 1 :]
        module = next((m for m in modules if name in m.env.inputs), None)
        if module is None:
            raise CliError(f"no input named {name}", 2)
        try:
            with open(file, encoding="utf-8") as f:
                text = f.read()
        except OSError:
            raise doc_error(name, f"bound document cannot be read: {file}") from None
        # `name=doc.yaml` is read as YAML by its extension (docs/tooling/05_render.md §2)
        if is_yaml_path(file):
            try:
                raw = read_yaml(text)
            except YamlError as e:
                raise doc_error(
                    name, f"bound document is not well-formed YAML: {file}: {e}"
                ) from None
        else:
            try:
                raw = read_json(text)
            except Exception:
                raise doc_error(name, f"bound document is not well-formed JSON: {file}") from None
        binds.append({"module": module, "input": name, "raw": raw})
    return binds


def form_overrides(flags: dict[str, Any]) -> dict[str, Any]:
    """`--format json|yaml`, `--indent n`, `--pretty`: the layout of every
    document emitted (docs/tooling/05_render.md §3.4, §4); raises CliError
    (status 2) for a usage error. `json` is the --json report: it carries
    the document itself, whatever the layout."""
    out: dict[str, Any] = {"format": None, "indent": None, "json": bool(flags.get("json"))}
    fmt = flags.get("format")
    if fmt is not None:
        if fmt not in ("json", "yaml"):
            raise CliError(
                f"--format expects json or yaml, got {'nothing' if fmt is True else fmt}", 2
            )
        if fmt == "yaml" and out["json"]:
            raise CliError("--json reports are JSON: it cannot be combined with --format yaml", 2)
        out["format"] = fmt
    indent = flags.get("indent")
    if indent is not None and flags.get("pretty"):
        raise CliError("--indent and --pretty exclude each other", 2)
    if indent is not None:
        if (
            not isinstance(indent, str)
            or not re.match(r"^(0|[1-9][0-9]?)$", indent)
            or int(indent) > 16
        ):
            got = "nothing" if indent is True else indent
            raise CliError(f"--indent expects an integer in 0..16, got {got}", 2)
        out["indent"] = int(indent)
    elif flags.get("pretty"):
        out["indent"] = 2
    return out


def evaluate_file(
    path: str,
    outputs: list[str] | None,
    input_specs: list[str] | None = None,
    over: dict[str, Any] | None = None,
    templates: list[str] | None = None,
) -> Any:
    """Returns (exit_code, document_for_stdout, diagnostics, notes) — notes are
    bare stderr lines printed after the diagnostics; raises CliError for a bad
    --input or --output spec (status 2). What to emit, and where (§5.5): each
    `--output name[=file]` names a root — an output, or an input bound by
    --input or demanded through its fallback — and the file its document goes
    to (stdout without one); with no --output, the entry module's exported
    outputs, as one object keyed by name, on stdout."""
    over = over or {"format": None, "indent": None, "json": False}
    # what to emit, and where (§5.5, docs/tooling/05_render.md §3.2): each
    # `--output name[=file|dir|-]` names a root and where its document goes:
    # the file given, `-` for stdout, or, alone, the file the root's @render
    # declares, else stdout
    targets: list[tuple[str, str | None]] = []
    for spec in outputs or []:
        name, _, dest = spec.partition("=")
        file = dest if "=" in spec else None
        if not name or file == "":
            raise CliError(f"--output expects name or name=file, got {spec}", 2)
        targets.append((name, file))
    r = open_universe(path)
    if r["diags"] or r["entry"] is None:
        return 1, None, r["diags"], []
    entry = r["entry"]
    checks = [
        dict(d, file=_file_tag(path, entry, m.path))
        for m in r["modules"]
        for d in check_module(m.decls, m.env)
    ]
    if any(d["severity"] == "error" for d in checks):
        return 1, None, checks, []
    # each target's declared form (§3): an invalid @render is E7004 at
    # emission and the root is not emitted; the others still are
    forms: list[Form] = []
    module_dirs: list[str] = []
    for n, _ in targets:
        found = next(
            (
                (d, m)
                for m in r["modules"]
                for d in m.decls
                if d["d"] == "output" and d["name"] == n
            ),
            None,
        )
        forms.append(declared_form(found[0]) if found is not None else Form())
        module_dirs.append(os.path.dirname(found[1].path if found is not None else entry.path))
    # the templates named by --template (§3.4): `[root=]path`, `-` for
    # standard input; a root named must be emitted, and once
    tpl_flags: dict[str, str] = {}  # "" names every root
    for spec in templates or []:
        m = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=([\s\S]+)$", spec)
        root, tpath = (m.group(1), m.group(2)) if m else ("", spec)
        if not tpath:
            raise CliError(f"--template expects [root=]path, got {spec}", 2)
        if root and not any(n == root for n, _ in targets):
            raise CliError(f"--template {root}=: no --output {root}", 2)
        if root in tpl_flags:
            raise CliError(
                f"--template {root}= given twice" if root else "--template given twice", 2
            )
        tpl_flags[root] = tpath

    # destinations (§3.2, §6): one root at most to stdout; a fan-out root
    # goes to a directory, never to stdout
    def fan_out(i: int) -> bool:
        return forms[i].error is None and forms[i].each is not None

    def to_stdout(i: int) -> bool:
        dest = targets[i][1]
        if dest == "-":
            return True
        if dest is not None:
            return False
        return forms[i].error is None and forms[i].file is None

    for i, (n, sel) in enumerate(targets):
        if not fan_out(i):
            continue
        if sel == "-":
            raise CliError(f"--output {n}=-: a fan-out root cannot go to stdout", 2)
        if sel is None and forms[i].file is None:
            raise CliError(
                f"--output {n}: a fan-out root needs a directory ({n}=dir, or file in @render)", 2
            )
    if sum(1 for i in range(len(targets)) if not fan_out(i) and to_stdout(i)) > 1:
        raise CliError("--output: at most one document can go to stdout", 2)
    u = run_universe(r["modules"], entry, input_binds(r["modules"], input_specs or []))
    # a warning of the checks (W0001) is reported with the run's diagnostics
    diags = checks + [dict(d, file=path) for d in u["diags"]]
    errs = [d for d in diags if d["severity"] == "error"]
    if errs:
        return 1, None, diags, []
    eng = u["eng"]
    names = (
        [n for n, _ in targets]
        if targets
        else [o["name"] for o in entry.env.outputs if o.get("exported")]
    )
    notes = [f"no root named {n}" for n in names if n not in entry.env.roots]
    if notes:
        return 1, None, diags, notes

    def doc(n: str) -> Any:
        return read_json(eng.serialize(entry.env.roots[n], n))

    text = None
    bad = False
    if not targets:
        if not names:
            notes.append(f"{path}: exports no output; --output <name> selects a root")
        all_docs = JObj([(n, doc(n)) for n in names])
        # a --json report carries the document itself, whatever the layout
        text = (
            to_json(all_docs) + "\n"
            if over["json"]
            else layout(all_docs, over["format"] or "json", over["indent"])
        )
    else:
        # templates are read once (§3.3): by absolute path, or standard input
        texts: dict[str, str | None] = {}

        def read_tpl(abs_: str) -> str | None:
            if abs_ not in texts:
                try:
                    with open(abs_, encoding="utf-8") as fh:
                        texts[abs_] = fh.read()
                except OSError:
                    texts[abs_] = None
            return texts[abs_]

        stdin_text: str | None = None
        for i, (n, sel) in enumerate(targets):
            form = forms[i]
            if form.error is not None:
                diags.append(
                    {
                        "file": path,
                        "severity": "error",
                        "code": "E7004",
                        "message": form.error,
                        "path": n,
                    }
                )
                bad = True
                continue
            # the template: the override, else the declared one, relative to the module's directory
            given = tpl_flags.get(n, tpl_flags.get(""))
            template: tuple[str, str, str] | None = None
            unreadable: str | None = None
            if given == "-":
                if stdin_text is None:
                    try:
                        stdin_text = sys.stdin.read()
                    except OSError:
                        stdin_text = None
                if stdin_text is None:
                    unreadable = "-"
                else:
                    template = ("-", stdin_text, os.getcwd())
            elif given is not None:
                abs_ = absolute(given)
                body = read_tpl(abs_)
                if body is None:
                    unreadable = given
                else:
                    template = (given, body, os.path.dirname(abs_))
            elif form.template is not None:
                abs_ = resolve_in(module_dirs[i], form.template)
                body = read_tpl(abs_)
                if body is None:
                    unreadable = form.template
                else:
                    template = (form.template, body, os.path.dirname(abs_))
            if unreadable is not None:
                diags.append(
                    {
                        "file": unreadable,
                        "severity": "error",
                        "code": "E7003",
                        "message": "template cannot be read",
                        "path": n,
                    }
                )
                bad = True
                continue
            try:
                em = emit_root(
                    Emission(
                        eng,
                        entry.env,
                        n,
                        entry.env.roots[n],
                        form,
                        over["format"],
                        over["indent"],
                        template,
                        read_tpl,
                    )
                )
            except RenderError as e:
                diags.append(dict(e.diag(), file=e.file if e.file is not None else path))
                bad = True
                continue
            where = None if sel == "-" else (sel if sel is not None else form.file)
            if isinstance(em, list):
                # a fan-out's files, in element order, under the directory
                for rel, body in em:
                    target = absolute(os.path.join(where or ".", rel))
                    try:
                        os.makedirs(os.path.dirname(target) or ".", exist_ok=True)
                        with open(target, "w", encoding="utf-8", newline="\n") as fh:
                            fh.write(body)
                    except OSError:
                        notes.append(f"cannot write {target}")
                        return 1, None, diags, notes
                continue
            if where is None:
                # the report's value: the document itself, or a template's text as a string
                text = (
                    (json_str(em) if template is not None else to_json(doc(n))) + "\n"
                    if over["json"]
                    else em
                )
                continue
            try:
                os.makedirs(os.path.dirname(where) or ".", exist_ok=True)
                with open(where, "w", encoding="utf-8", newline="\n") as fh:
                    fh.write(em)
            except OSError:
                notes.append(f"cannot write {where}")
                return 1, None, diags, notes
    return (1 if bad else 0), text, diags, notes


def validate_file(path: str, input_specs: list[str] | None = None) -> Any:
    """Single-file validation, module-aware like `check` and `evaluate`: load
    the universe, check every module, then evaluate with the --input documents
    bound (none bound is fine: fallbacks apply). Returns diagnostics, each
    carrying the file it is reported against; raises CliError for a bad --input."""
    r = open_universe(path)
    diags = [dict(d, file=path) for d in r["diags"]]
    entry = r["entry"]
    if diags or entry is None:
        return diags
    checks = [
        dict(d, file=_file_tag(path, entry, m.path))
        for m in r["modules"]
        for d in check_module(m.decls, m.env)
    ]
    if any(d["severity"] == "error" for d in checks):
        return checks
    u = run_universe(r["modules"], entry, input_binds(r["modules"], input_specs or []))
    # a warning of the checks (W0001) is reported beside the run's diagnostics
    return checks + [dict(d, file=path) for d in u["diags"]]


def _file_tag(given: str, entry: Any, module_path: str) -> str:
    """the file a diagnostic is reported against: the entry module by the
    path given on the command line, any other module by its absolute path"""
    return given if entry is not None and module_path == entry.path else module_path


def check_files(paths: list[str]) -> list[Any]:
    """`decl check`: load each entry (following imports), report load
    diagnostics and every module's static findings, tagged with their file."""
    out: list[Any] = []
    for f in paths:
        r = open_universe(f)
        out += [dict(d, file=f) for d in r["diags"]]
        for m in r["modules"]:
            out += [
                dict(d, file=_file_tag(f, r["entry"], m.path)) for d in check_module(m.decls, m.env)
            ]
    return out


USAGE = "\n".join(
    [
        "usage:",
        "  decl --version",
        "  decl check <files...>",
        "  decl evaluate <file> [--input name=doc.(json|yaml)]... [--output name[=file|dir|-]]...",
        "                       [--format json|yaml] [--indent n | --pretty] "
        "[--template [root=]path]...",
        "  decl validate <dir>",
        "  decl validate <file> [--input name=doc.(json|yaml)]... [--expect-errors E1,E2]",
        "  decl fmt <files...> [--check]",
        "  decl repl [file.decl] [--input name=doc.(json|yaml)]... "
        "[--script session.txt | --script -] [--compact]",
        "  (check / validate accept --json: diagnostics as a JSON array on stdout)",
    ]
)


def usage() -> int:
    print(USAGE, file=sys.stderr)
    return 2


def main(argv: list[str] | None = None) -> int:
    """The command line; the work runs on a thread with a large stack and a
    matching recursion limit: a member reading a member reading … nests one
    group of frames per hop, and a real document's chains run hundreds of
    hops deep (§9.9 sets no limit)."""
    if threading.current_thread() is not threading.main_thread():
        return _main(argv)
    plain_streams()
    result: list[int] = []
    sys.setrecursionlimit(large_stack(threading.stack_size))
    worker = threading.Thread(target=lambda: result.append(_main(argv)), name="decl")
    worker.start()
    worker.join()
    return result[0] if result else 1


def plain_streams() -> None:
    """Standard output and error as the reference writes them on every
    platform: UTF-8, and a line feed where the text has one. Left alone,
    Windows turns each into a carriage return and a line feed and encodes in
    the console's code page, and the documents stop being the same bytes."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(encoding="utf-8", newline="\n")


# The stack asked for, largest first. A platform refuses a size it cannot
# give with ValueError: CPython on Windows admits less than 256 MiB.
STACK_SIZES = (1 << 30, (1 << 28) - (1 << 16), 1 << 26)


def large_stack(set_size: Callable[[int], int]) -> int:
    """Ask for the largest stack the platform gives, and answer the recursion
    limit that goes with it: a million frames for a GiB, fewer in proportion,
    and the interpreter's own limit where no size is accepted."""
    for size in STACK_SIZES:
        try:
            set_size(size)
        except ValueError:
            continue
        return 1_000_000 * size // (1 << 30)
    return sys.getrecursionlimit()


def _main(argv: list[str] | None = None) -> int:
    if argv is None:
        argv = sys.argv[1:]
    if not argv:
        return usage()
    cmd, args = argv[0], argv[1:]
    # `decl --version`: the package's version, the same string on every registry
    if cmd == "--version":
        from .api import __version__

        print(f"decl {__version__}")
        return 0
    # `decl repl`: its own argument syntax (docs/tooling/02_repl.md)
    if cmd == "repl":
        from .repl import run_repl

        return run_repl(args)
    if cmd == "mcp":
        return run_mcp(args)
    flags: dict[str, Any] = {}
    input_flags: list[Any] = []  # --input name=doc.json, repeatable
    output_flags: list[Any] = []  # --output name[=file|dir|-], repeatable
    template_flags: list[Any] = []  # --template [root=]path, repeatable
    pos: list[Any] = []
    i = 0
    while i < len(args):
        a = args[i]
        if a.startswith("--"):
            name = a[2:]
            if (
                name in ("output", "input", "expect-errors", "format", "indent", "template")
                and i + 1 < len(args)
                and not args[i + 1].startswith("--")
            ):
                if name == "input":
                    input_flags.append(args[i + 1])
                elif name == "output":
                    output_flags.append(args[i + 1])
                elif name == "template":
                    template_flags.append(args[i + 1])
                else:
                    flags[name] = args[i + 1]
                i += 2
                continue
            flags[name] = True
        else:
            pos.append(a)
        i += 1
    json_mode = bool(flags.get("json"))
    collected: list[Any] = []
    if cmd == "check":
        if not pos:
            return usage()
        diags = check_files(pos)
        for d in diags:
            _print_diag(
                d["file"], {k: v for k, v in d.items() if k != "file"}, collected, json_mode
            )
        if not diags:
            print(f"ok: {len(pos)} entry file(s) check clean", file=sys.stderr)
        if json_mode:
            print(_dumps(collected))
        # a warning (W0001) is reported, not a failure
        return 1 if any(d["severity"] == "error" for d in diags) else 0
    if cmd == "fmt":
        if not pos:
            return usage()
        changed = bad = 0
        for f in pos:
            try:
                with open(f, encoding="utf-8") as fh:
                    src = fh.read()
            except OSError:
                print(f"{f}: cannot be read", file=sys.stderr)
                bad += 1
                continue
            try:
                out = format_source(src)
            except ValueError as e:
                print(f"{f}: {e}", file=sys.stderr)
                bad += 1
                continue
            if out != src:
                changed += 1
                if flags.get("check"):
                    print(f"would reformat {f}", file=sys.stderr)
                else:
                    with open(f, "w", encoding="utf-8", newline="\n") as fh:
                        fh.write(out)
                    print(f"reformatted {f}", file=sys.stderr)
        return 1 if (bad or (flags.get("check") and changed)) else 0
    if cmd == "evaluate":
        if not pos:
            return usage()
        try:
            over = form_overrides(flags)
            code, text, diags, notes = evaluate_file(
                pos[0], output_flags, input_flags, over, template_flags
            )
        except CliError as e:
            if e.status == 2:
                print(e, file=sys.stderr)
                return 2  # a usage error: no report
            code, text, diags, notes = e.status, None, e.diagnostics, [str(e)] if str(e) else []
        for d in diags:
            _print_diag(
                d.get("file", pos[0]),
                {k: v for k, v in d.items() if k != "file"},
                collected,
                json_mode,
            )
        for n in notes:
            print(n, file=sys.stderr)
        if json_mode:
            print(
                f'{{"ok":{"true" if code == 0 else "false"},'
                f'"value":{text.rstrip() if text is not None else "null"},'
                f'"diagnostics":{_dumps(collected)}}}'
            )
        elif text is not None:
            sys.stdout.write(text)
        return code
    if cmd == "validate":
        if not pos:
            return usage()
        target = pos[0]
        if flags.get("expect-errors") is True:
            print("--expect-errors expects a list of codes: E1,E2", file=sys.stderr)
            return 2
        if os.path.isdir(target):
            ok = fail = 0
            for v in judge_corpus(os.path.abspath(target)):
                if v["ok"]:
                    ok += 1
                else:
                    fail += 1
                    print(f"FAIL {v['file']} {v['detail']}", file=sys.stderr)
            print(f"{ok} ok, {fail} failed", file=sys.stderr)
            return 1 if fail else 0
        try:
            diags = validate_file(target, input_flags)
        except CliError as e:
            if e.status == 2:
                print(e, file=sys.stderr)
                return 2  # a usage error: no report
            diags = [dict(d, file=target) for d in e.diagnostics]
        for d in diags:
            _print_diag(
                d.get("file", target),
                {k: v for k, v in d.items() if k != "file"},
                collected,
                json_mode,
            )
        if json_mode:
            print(_dumps(collected))
        err_codes = [d.get("code") or "" for d in diags if d["severity"] == "error"]
        expect = flags.get("expect-errors")
        if isinstance(expect, str):
            want = [w.strip() for w in expect.split(",") if w.strip()]
            missing = [w for w in want if w not in err_codes]
            extra = [c for c in err_codes if c not in want]
            if missing or extra:
                if missing:
                    print(f"expected error(s) not reported: {', '.join(missing)}", file=sys.stderr)
                if extra:
                    print(f"unexpected error(s): {', '.join(extra)}", file=sys.stderr)
                return 1
            print(f"ok: expected errors reported ({', '.join(want) or 'none'})", file=sys.stderr)
            return 0
        return 1 if err_codes else 0
    return usage()


def _parse_named_path_spec(raw: str, suffix_pattern: str) -> dict[str, str] | None:
    eq = raw.find("=")
    if eq == 0:
        return None
    if eq > 0:
        spec_id = raw[:eq].strip()
        spec_path = raw[eq + 1 :]
        if not spec_id or not spec_path:
            return None
        return {"id": spec_id, "path": spec_path}
    stem = re.sub(suffix_pattern, "", os.path.basename(raw), flags=re.IGNORECASE)
    if not stem:
        return None
    return {"id": stem, "path": raw}


def mcp_usage() -> int:
    print(
        "usage:\n"
        "  decl mcp --version\n"
        "  decl mcp --help\n"
        "  decl mcp [--model [id=]path]... [--transition [id=]path]... [--pin [id=]sha256]...\n"
        "           [--rule-policy locked|append-only|mutable] [--allow-rule-weakening]\n"
        "           [--inspect-only] [--allow-extension name]... [--advertise-locked-policy-tools]"
    )
    return 0


def run_mcp(mcp_args: list[str]) -> int:
    from .api import __version__
    from .ir import universe_to_ir
    from .mcp import AgentWorkspace, McpServerCore

    if "--version" in mcp_args:
        print(f"decl-mcp {__version__}")
        return 0
    if "--help" in mcp_args or "-h" in mcp_args:
        return mcp_usage()

    model_specs: list[dict[str, str]] = []
    transition_specs: list[dict[str, str]] = []
    named_pins: dict[str, str] = {}
    bare_pins: list[str] = []
    seen_ids: set[str] = set()
    rule_policy = "locked"
    forbid_rule_weakening = True
    data_policy = "validate_and_evaluate"
    advertise_locked_policy_tools = True
    allowed_extensions: list[str] = []

    i = 0
    while i < len(mcp_args):
        a = mcp_args[i]
        if a == "--model":
            i += 1
            val = mcp_args[i] if i < len(mcp_args) else ""
            if not val:
                print("decl mcp: --model requires [id=]path", file=sys.stderr)
                return 2
            spec = _parse_named_path_spec(val, r"\.(ir\.json|schema\.json|decl|json)$")
            if spec is None:
                print(f"decl mcp: invalid --model spec '{val}'", file=sys.stderr)
                return 2
            if spec["id"] in seen_ids:
                print(f"decl mcp: duplicate artifact id '{spec['id']}'", file=sys.stderr)
                return 2
            seen_ids.add(spec["id"])
            model_specs.append(spec)
        elif a == "--transition":
            i += 1
            val = mcp_args[i] if i < len(mcp_args) else ""
            if not val:
                print("decl mcp: --transition requires [id=]path", file=sys.stderr)
                return 2
            spec = _parse_named_path_spec(val, r"\.(transition\.json|json)$")
            if spec is None:
                print(f"decl mcp: invalid --transition spec '{val}'", file=sys.stderr)
                return 2
            if spec["id"] in seen_ids:
                print(f"decl mcp: duplicate artifact id '{spec['id']}'", file=sys.stderr)
                return 2
            seen_ids.add(spec["id"])
            transition_specs.append(spec)
        elif a == "--pin":
            i += 1
            val = mcp_args[i] if i < len(mcp_args) else ""
            if not val:
                print("decl mcp: --pin requires [id=]sha256", file=sys.stderr)
                return 2
            eq = val.find("=")
            if eq == 0:
                print(f"decl mcp: invalid --pin spec '{val}'", file=sys.stderr)
                return 2
            if eq > 0:
                pid = val[:eq].strip()
                sha = val[eq + 1 :].strip()
                if not pid or not sha:
                    print(f"decl mcp: invalid --pin spec '{val}'", file=sys.stderr)
                    return 2
                named_pins[pid] = sha
            else:
                bare_pins.append(val.strip())
        elif a == "--rule-policy":
            i += 1
            val = mcp_args[i] if i < len(mcp_args) else ""
            if val in ("locked", "mutable"):
                rule_policy = val
            elif val in ("append-only", "append_only"):
                rule_policy = "append_only"
            else:
                print(
                    "decl mcp: --rule-policy must be locked|append-only|mutable",
                    file=sys.stderr,
                )
                return 2
        elif a == "--allow-rule-weakening":
            forbid_rule_weakening = False
        elif a == "--inspect-only":
            data_policy = "inspect_only"
        elif a == "--allow-extension":
            i += 1
            ext = mcp_args[i] if i < len(mcp_args) else ""
            if not ext:
                print("decl mcp: --allow-extension requires extension name", file=sys.stderr)
                return 2
            if ext not in allowed_extensions:
                allowed_extensions.append(ext)
        elif a == "--advertise-locked-policy-tools":
            advertise_locked_policy_tools = True
        else:
            print(f"decl mcp: unknown option '{a}'", file=sys.stderr)
            return 2
        i += 1

    total_artifacts = len(model_specs) + len(transition_specs)
    if bare_pins and (len(bare_pins) > 1 or total_artifacts != 1):
        print(
            "decl mcp: --pin <sha256> without id= requires exactly one artifact",
            file=sys.stderr,
        )
        return 2
    for pin_id in named_pins:
        if pin_id not in seen_ids:
            print(f"decl mcp: --pin references unknown artifact id '{pin_id}'", file=sys.stderr)
            return 2

    sole_pin = bare_pins[0] if len(bare_pins) == 1 else None
    ws = AgentWorkspace(
        policy={
            "rule_policy": rule_policy,
            "forbid_rule_weakening": forbid_rule_weakening,
            "advertise_locked_policy_tools": advertise_locked_policy_tools,
            "data_policy": data_policy,
            "extension_policy": {
                "allow_non_portable": bool(allowed_extensions),
                "allowed_extensions": allowed_extensions,
            },
        }
    )

    try:
        for spec in model_specs:
            file_path = os.path.abspath(spec["path"])
            if not os.path.exists(file_path):
                print(f"decl mcp: model file not found: {spec['path']}", file=sys.stderr)
                return 1
            expected_sha = named_pins.get(spec["id"], sole_pin)
            pinned = expected_sha is not None or rule_policy != "mutable"
            opts: dict[str, Any] = {"source": spec["path"], "pinned": pinned}
            if expected_sha is not None:
                opts["expected_sha256"] = expected_sha
            lower = file_path.lower()
            if lower.endswith(".decl"):
                ir_res = universe_to_ir(file_path)
                if not ir_res["ok"] or ir_res["envelope"] is None:
                    diags = ir_res["diagnostics"]
                    msg = diags[0]["message"] if diags else f"failed to compile {spec['path']}"
                    print(f"decl mcp: {msg}", file=sys.stderr)
                    return 1
                ws.register_model(spec["id"], ir_res["envelope"], opts)
            else:
                with open(file_path, encoding="utf-8") as fh:
                    text = fh.read()
                if lower.endswith(".ir.json"):
                    ws.register_model(spec["id"], text, opts)
                elif lower.endswith(".schema.json"):
                    parsed = json.loads(text)
                    if not isinstance(parsed, dict):
                        print(f"decl mcp: {spec['path']} must be a JSON object", file=sys.stderr)
                        return 1
                    ws.register_schema(spec["id"], parsed, opts)
                else:
                    parsed = json.loads(text)
                    if isinstance(parsed, dict) and parsed.get("ir_version") in (
                        "decl-ir/v1",
                        "1.0",
                    ):
                        ws.register_model(spec["id"], text, opts)
                    elif isinstance(parsed, dict):
                        ws.register_schema(spec["id"], parsed, opts)
                    else:
                        print(
                            f"decl mcp: unsupported model file {spec['path']}",
                            file=sys.stderr,
                        )
                        return 1

        for spec in transition_specs:
            file_path = os.path.abspath(spec["path"])
            if not os.path.exists(file_path):
                print(f"decl mcp: transition file not found: {spec['path']}", file=sys.stderr)
                return 1
            expected_sha = named_pins.get(spec["id"], sole_pin)
            pinned = expected_sha is not None or rule_policy != "mutable"
            with open(file_path, encoding="utf-8") as fh:
                text = fh.read()
            opts = {"source": spec["path"], "pinned": pinned}
            if expected_sha is not None:
                opts["expected_sha256"] = expected_sha
            ws.register_transition(spec["id"], text, opts)
    except Exception as exc:
        print(f"decl mcp: {exc}", file=sys.stderr)
        return 1

    server = McpServerCore(ws)
    for line in sys.stdin:
        out = server.handle_line(line)
        if out is not None:
            sys.stdout.write(f"{out}\n")
            sys.stdout.flush()
    return 0
