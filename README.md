# Decl Language

**Describe your data.**

**Decl** is a **semantic modeling language for structured data**. Describe types,
values, derived values, relationships, constraints, and diagnostics in one
executable model — a single source of truth for generating data and validating
the documents you receive. Evaluation produces *(resolved values, diagnostics)*.

**Trees describe structure. Graphs describe relationships. Decl models both.**
Composition forms the data's tree; `ref<T>` adds typed relationships between
places in that tree. References are checked, serialize as canonical paths, and
can be queried in reverse with `$referrers`.

**Values describe content. References preserve identity.** Two entities can have
equal values and still be different targets. Identity is a canonical place in
an evaluation universe; it does not persist automatically when that place moves.
See the [runnable identity example](docs/guide/06_identity_and_relationships.md).

**More semantics, not more programming.** Decl keeps a pure, deterministic,
terminating core focused on data meaning. The host owns I/O and application
workflows. Configuration, hardware models, and agent-assisted validation are
applications of the same core.

Start with the [Service Graph walkthrough](docs/guide/01_overview_by_example.md),
then explore the [hardware interconnect](docs/examples/01_interconnect.decl).
Try both in the [browser playground](https://decl-lang.org/playground/).

- **Describe** — declare types, schemas, constraints, and diagnostics in a
  form people can read and review.
- **Generate** — deterministically evaluate defaults, derived properties, and
  comprehensions into canonical JSON, byte-identical on every run and every
  implementation — and emit each output in the form its `@render`
  declares: YAML, indented JSON, or text from a template, one file per
  element ([docs/tooling/05_render.md](docs/tooling/05_render.md)).
- **Validate** — check both language-defined values and externally supplied
  data against the same rules, producing diagnostics with stable ids.

Design goals:

- **JSON superset** — every JSON document is a valid Decl value; external
  data becomes a validation target without conversion.
- **Pure, deterministic, terminating** — no side effects and no recursion, so
  every evaluation terminates; the same input yields the same values and the
  same diagnostics regardless of implementation.
- **First-class diagnostics** — constraints and diagnostics are language
  constructs with stable ids, severities, and message templates.
- **No domain-specific features** — domain semantics (hardware, networking,
  configuration, …) are expressed at the library level with types, derived
  properties, functions, and constraints, never as language keywords.

## Install

The `decl` command ships through several channels:

```bash
npm install -g decl-lang          # npm — the TypeScript reference implementation (Node.js ≥ 22)
pip install decl-lang             # PyPI — the native Python implementation (no Node.js)
cargo install decl-lang           # crates.io — the native Rust implementation
brew install luuvish/tap/decl-lang    # Homebrew tap
```

```bash
decl check schema.decl                     # parse + static checks (module-aware)
decl evaluate site.decl                    # the exported outputs -> JSON on stdout
decl evaluate site.decl --output site=site.json --output report   # one document to a file, one to stdout
decl evaluate cfg.decl --input deployed=doc.json --output deployed   # bind a document, emit its completed value
decl validate cfg.decl --input deployed=doc.json --expect-errors E4001
decl fmt --check src/*.decl                # canonical formatting
decl repl site.decl                        # an interactive session over the module (docs/tooling/02_repl.md)
decl mcp --model cfg=cfg.decl              # MCP server over stdio for AI agent validation & repair (docs/tooling/06_mcp.md)
```

Python users also get an API (`decl.evaluate`, `decl.check`,
`decl.validate`, `decl.format_source`); JavaScript users import the
library entry of `decl-lang`. See [packaging/README.md](packaging/README.md)
for the channels and release procedure.

## Implementations

Decl is implemented three times — `decl-ts/`, `decl-rs/`, `decl-py/` — and the three must be
indistinguishable: **one behavior, three implementations**. The Node
side is one npm workspace (root `package.json`), Rust a Cargo workspace
(root `Cargo.toml`); `packaging/` holds distribution channels, not source.

| Directory | Language | Package | Scope |
|---|---|---|---|
| [`decl-ts/`](decl-ts/README.md) | TypeScript — the **reference implementation** | npm `decl-lang` | the whole language: parser binding, static checker, evaluator, validation, packages, formatter, `decl-lsp`; `decl-lang/core` runs in browsers too |
| [`decl-rs/`](decl-rs/README.md) | Rust — native implementation | crates.io `decl-lang` | the whole language, natively: `decl check` / `evaluate` / `validate` / `fmt`, packages, and `decl-lsp` — no Node or wasm |
| [`decl-py/`](decl-py/README.md) | Python — native implementation + API | PyPI `decl-lang` | the whole language, natively: `decl check` / `evaluate` / `validate` / `fmt`, packages, `decl-lsp`, and a Python API — no Node.js |
| `tree-sitter-decl/` | C (tree-sitter) | — | the one grammar every implementation compiles or loads |
| `tests/` | — | — | the shared conformance corpus (`validation/`, `modules/`, `packages/`) and the parity harness (`parity/`) |

Each implementation mirrors the same module layout (`parse`, `semantics`,
`subsume`, `infer`, `checker`, `engine`, `module`, `package`, `fmt`, `lsp`,
`cli`), so a rule of the language lives in the same-named file in all three. A change to the language's behavior
lands in all three in one change, and the gate is:

```bash
mise install       # the pinned Node, Python, and Rust (mise.toml)
make verify        # each implementation's tests, then tests/parity/differential.py
```

What a development machine needs before that (git, make, a C compiler,
mise) and every tool's version: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

The parity harness diffs the Rust and Python implementations against the
reference byte for byte: static diagnostics over every fixture and
example (`check`), evaluation reports (`ok`, canonical JSON,
diagnostics) over every output-bearing module, documents bound to
`input` roots, formatter output for every parseable module, package
resolution and lock diagnostics, and one scripted language-server
session. CI runs it on every push (`.github/workflows/verify.yml`). The
website's playground runs the reference implementation's platform-neutral
core (`decl-lang/core`) in the browser.

## Status

**Specification v0.4.6 (2026-09-08)** — v0.1 was frozen on 2026-08-31,
revised through the v0.2 cycle (D31–D33, D29 amended), v0.3 (member
kinds by shape and hidden members `x$ = e`: D4 amended, D34), v0.4
(D35: rendering is tooling, declared in the module with `@render`), and
within it v0.4.1–v0.4.6: a record flows into a map (D36), `$referrers`
answers in rounds, `std.array` grows `sort` / `sort_by` / `unique` /
`reverse`, a computed document binds at its site, discrimination is
hierarchical, and a `match` subject is a value position
([docs/REVISIONS.md](docs/REVISIONS.md)). All roadmap phases are
complete: the tree-sitter grammar, the TypeScript reference
implementation with its full static checker, modules and packages with
a reproducible lock, the complete standard library, the `decl` CLI /
formatter / LSP, real-world validation on three domain examples
(`examples/`), `decl repl`, the full language server, the VS Code and
Zed extensions (`docs/tooling/`), and — Phase 10 (2026-09-06) — the
renderer: documents in YAML, `@render`, a template dialect, fan-out,
identical in the three implementations. The test suites of the three
implementations, the fixture corpus (`tests/validation`), the session
corpus (`tests/repl`), the render corpus (`tests/render`), and the
parity harness are the conformance baseline.

## Documents

- **Website** — <https://decl-lang.org/>: the guide, the
  specification, the examples, and a browser playground (built from
  `docs/` by [site/](site/README.md))
- [ROADMAP.md](ROADMAP.md) — development roadmap; owns the plan and progress
- [docs/](docs/README.md) — language documentation: design charter,
  the normative specification (13 chapters), the guide, and the
  benchmark cases
- [decl-ts/](decl-ts/README.md) — the reference implementation, CLI,
  formatter, and LSP server; [decl-rs/](decl-rs/README.md) and
  [decl-py/](decl-py/README.md) — the native runtimes
- [examples/](examples/) — domain examples used for real-world validation
- [packaging/](packaging/README.md) — distribution channels and releases
