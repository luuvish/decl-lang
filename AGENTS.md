# AGENTS.md

Guidance for coding agents working in this repository.

## Project Overview

Decl is a general-purpose declarative language for describing, generating, and
validating structured data with strong type safety and constraint checking.

This repository holds the language's **frozen v0.1 specification**
(docs/, authored from scratch in Phase 0 and gated by the `spike/`
evaluator) and, phase by phase, its implementation: tree-sitter parser
(Phase 1), TypeScript reference implementation (Phase 2), modules and
stdlib (3), CLI/LSP (4), real-world validation (5).

`ROADMAP.md` owns the phase plan, exit criteria, and progress status; update
its phase table when a phase advances.

## Working Rules

- Documents are written in English.
- The specification under `docs/specification/` (v0.1, **frozen**) is the
  single source of truth; design decisions and spec chapters must never be
  left diverged.
- Post-freeze spec changes are **revisions**: amend the charter decision,
  every affected chapter, and `docs/REVISIONS.md` in one change.
- Update the doc index in `docs/README.md` when adding documentation.
- `docs/DEVELOPMENT.md` records the toolchains and versions the
  repository is developed and verified with, and the version policy
  (minimums in the manifests, pins in `mise.toml` — `mise install`
  gives a machine the versions CI uses); update it when a requirement
  changes.

## Implementations — one behavior, three times

| Directory | Role | Package |
|---|---|---|
| `decl-ts/` | the **reference implementation**: the whole language (parser binding, checker, evaluator, packages, formatter, `@render`/YAML, REPL, `decl-lsp`, plus the parser-free semantic core, `Type.*` schemas, transitions, and `AgentWorkspace`/`decl mcp`); its platform-neutral core (`decl-lang/core`) also runs in browsers and edge workers | npm `decl-lang` |
| `decl-rs/` | the whole language natively: `decl` (`check` / `evaluate` / `validate` / `fmt` / `repl` / `mcp`, packages), `decl-lsp`, and the `decl_lang::core` semantic/schema/transition/MCP API | crates.io `decl-lang` |
| `decl-py/` | the whole language natively: `decl` (`check` / `evaluate` / `validate` / `fmt` / `repl` / `mcp`), `decl-lsp`, and Python APIs (`decl` + parser-free `decl.core`) — no Node.js | PyPI `decl-lang` |
| `tree-sitter-decl/` | the single grammar all three use | — |
| `extension/vscode/`, `extension/zed/` | the editor extensions (docs/tooling/04_extension.md): clients of `decl-lsp`, the grammar's queries; `extension/neovim/`, `extension/helix/`, `extension/emacs/`, `extension/vim/`, `extension/sublime/` are configurations (a mode, a syntax, a package), not extensions, and `extension/smoke-editors.sh` checks them | Marketplace / Open VSX, the Zed registry (planned) |
| `tests/` | the shared corpora (`validation/`, `modules/`, `packages/`, `subsume/`, `golden/`, `repl/`, `api/`, `lsp/`, `render/`, `ir/`, `schema/`, `transition/`, `mcp/`, `fmt/`, `cli/`, `internal/`) and the parity harness (`parity/`) — see `tests/README.md` | — |

The three sit side by side at the top level, named by language
(`decl-ts`, `decl-rs`, `decl-py`) beside the grammar
(`tree-sitter-decl/`) and the editor extensions (`extension/vscode`,
`extension/zed`) — the Node side (`decl-ts`, `tree-sitter-decl`, `site`,
`extension/vscode`) is one npm workspace rooted at the top-level
`package.json` (single lockfile, `npm ci` once at the root), and
`decl-rs` is a member of the Cargo workspace rooted at the top-level
`Cargo.toml` (`cargo build` at the root, binary in `target/`).
`packaging/` is different: distribution channels and the Homebrew tap,
not source. The three mirror one module layout; a language rule lives
in the same-named file everywhere:

| Concept | `decl-ts/src` | `decl-rs/src` | `decl-py/src/decl` |
|---|---|---|---|
| AST | `ast.ts` | `ast.rs` | dict-shaped, built by `parse.py` |
| CST → AST | `parse.ts` | `parse.rs` | `parse.py` |
| values, environment, type resolution | `semantics.ts` | `semantics.rs` | `semantics.py` |
| subsumption ⊑ | `subsume.ts` | `subsume.rs` | `subsume.py` |
| binding, evaluation, validation, serialization | `engine.ts` | `engine.rs` | `engine.py` |
| query evaluator | `qengine/` | `qengine/` | `qengine/` |
| single-module pipeline, source-level report (`evaluateSource`) | `pipeline.ts` | `pipeline.rs` | `pipeline.py` |
| modules and the universe | `module.ts` | `module.rs` | `module.py` |
| packages: manifest, resolver, lock | `package.ts` | `package.rs` | `package.py` |
| static checker, expression inference | `checker.ts`, `infer.ts` | `checker.rs`, `infer.rs` | `checker.py`, `infer.py` |
| canonical formatter | `fmt.ts` | `fmt.rs` | `fmt.py` |
| YAML Core Schema and `@render` tooling | `yaml.ts`, `render.ts` | `yaml.rs`, `render.rs` | `yaml.py`, `render.py` |
| corpus judgment | `conformance.ts` | `conformance.rs` | `conformance.py` |
| public library API | `api.ts` | `api.rs` | `api.py` |
| session object (universe + operation log), the REPL | `session.ts`, `repl.ts` | `session.rs`, `repl.rs` | `session.py`, `repl.py` |
| portable semantic IR (`decl-ir/v1`) and syntax-free core model (`CompiledModel`) | `ir.ts`, `core-model.ts` | `ir.rs`, `core_model.rs` | `ir.py`, `core_model.py` |
| canonical `Type.*` schemas, symbolic `Expr`, dependency graphs, host adapters, Draft 2020-12 JSON Schema bridge | `schema.ts`, `json-schema.ts` | `schema.rs`, `json_schema.rs` | `schema.py`, `json_schema.py` |
| state transition contracts (`decl-transition/v1`), entity identity diff, 3-way merge | `transition.ts` | `transition.rs` | `transition.py` |
| parser-free `AgentWorkspace`, `AuthorityPolicy`, `computeRuleDelta`, `AuditRecord`, `McpServerCore` | `mcp.ts` | `mcp.rs` | `mcp.py` |
| language server | `lsp-core.ts` (every answer), `lsp.ts` (stdio), `lsp-web.ts` (a web worker) | `lsp.rs` (+ `lsp_main.rs`) | `lsp.py` |
| command line | `cli.ts` | `cli.rs` (+ `main.rs`) | `cli.py` (+ `__main__.py`) |
| platform and parser-free entries: locating the grammar (Rust and Python compile it in; TypeScript loads a wasm, from disk in `node.ts` or from a URL) and reaching files (TypeScript through a host: disk under Node, memory in a browser) | `host.ts`, `node.ts`, entries `core.ts` (platform-neutral, parser-free core APIs) / `index.ts` (Node) | `lib.rs` (incl. `decl_lang::core`) | `core.py` (parser-free), `_tree_sitter/` |

Rules:

- **Every behavior change lands in all three implementations in one
  change** (the TypeScript reference first; then Rust and Python, which
  are faithful ports — keep their structure and names aligned).
- **The performance layer may diverge per language.** A language's value
  and path representation, hot-path data structures, and choice of
  allocator are free to differ where an idiomatic form is faster (Rust,
  for instance, holds strings and path segments as `Rc<str>`, paths and
  scope locals as shared/chained structures, and links a fast allocator
  into its binaries; the reference keeps map-and-vector shapes). The rule
  above still binds observable behavior: output stays byte-identical and
  the parity gate is the proof; only the representation behind it diverges.
- **`make verify` is the gate** and must pass before a commit: each
  implementation's own tests, then `tests/parity/differential.py`,
  which diffs the Rust and Python implementations against the reference
  byte for byte — exit code, standard output, and standard error of every
  command line: `check` and `evaluate` (with and without `--json`) over
  every fixture and example, documents bound to `input` roots
  (`validate --input`, `evaluate --input`), `fmt` output over every
  parseable module, `render` YAML/template outputs, package resolution and
  lock reports, `ir`/`schema`/`transition`/`mcp` API corpora, scripted
  `decl repl` and `decl mcp` stdio sessions, and scripted `decl-lsp`
  sessions. Diagnostic reports therefore have one field order
  (§12.2: `file, code, id, severity, message, path, location`; `location` is `{file, line, col}`, 1-based, on compile-time diagnostics) and one file-tag
  rule (the entry module by the path given, other modules by absolute
  path) in all three. CI runs the same gate (`.github/workflows/verify.yml`).
- A parity difference is a defect in whichever side diverges from the
  specification — fix the implementation, never the expectation.
- **Tests are shared data** (`tests/README.md`): fixtures, subsumption
  cases, golden outputs, and REPL sessions under `tests/` that all three
  implementations run; a per-language test only drives those corpora or
  covers a surface that exists in that language alone.

## Website (`site/`)

The website (Astro Starlight, published to GitHub Pages by
`.github/workflows/site.yml`) is generated **from** `docs/` and the
package READMEs by `site/scripts/sync-docs.mjs` at build time; the
synced pages under `site/src/content/docs/` are gitignored. Never edit
them — edit `docs/`. Hand-written pages are the landing page
(`index.mdx`), `start/`, and `playground.mdx`. The playground bundles
`decl-lang/core` (the reference implementation's platform-neutral entry,
`dist/core.js` built by `npm run build`) with Vite; the grammar's wasm
files are static assets under `site/public/playground/`.
Every ```decl block on the site must evaluate cleanly with the reference
implementation.

## Code Style

- **Each language's canonical form and lints** (docs/DEVELOPMENT.md,
  Quality tools): Prettier, ESLint, and `tsc` for TypeScript; rustfmt
  and clippy for Rust; ruff and mypy for Python. `make lint` must be
  clean and `make format` leaves the tree unchanged before a commit; a
  rule is switched off only in the configuration file, with its reason.
- **Tests**: one driver per corpus under each implementation's `tests/`,
  named `<corpus>_test.<ext>`; shared helpers in `tests/common/`; the
  internal checks of `tests/internal/checks.json` under
  `tests/internal/<module>_test.<ext>`, one per source module
- **Decl files**: 4-space indentation, no tabs, 100-char line width
- **Test fixtures**: descriptive `snake_case` filenames under `valid/` and
  `invalid/` per feature; `invalid/` files carry `@expect-error` /
  `@expect-message` / `@expect-phase` metadata comments

## Commit Messages

Use short, lower-case, descriptive messages without scopes (e.g., `refine docs`,
`resolve open items in lexical chapter`).
