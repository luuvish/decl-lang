//! Module loading, linking, and universe evaluation (module.ts, §8.1–8.5,
//! §8.8): files are modules, the import graph is acyclic, exports are
//! explicit; packages (§8.6–8.7) plug in through the resolver hook.
use crate::ast::*;
use crate::engine::{Engine, EngineEvaluateOptions, RootSrc};
use crate::package::Resolver;
use crate::parse::parse_source;
use crate::qengine::programs::Programs;
use crate::semantics::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// one in-memory module unit for pure {@link link_modules} linking
pub struct ModuleUnit {
    /// module identifier within a universe
    pub id: String,
    /// parsed or lowered declarations
    pub decls: Vec<Decl>,
}

/// one module of a universe
pub struct Module {
    /// the module's absolute path (or module identifier for pure universes)
    pub path: PathBuf,
    /// its declarations
    pub decls: Vec<Decl>,
    /// its environment, with its imports linked
    pub env: Rc<Env>,
    /// what it exports, by name (§8.2)
    pub exports: Rc<RefCell<HashMap<String, Export>>>,
}

/// a universe loaded from an entry module
pub struct LoadResult {
    /// every module, the entry included, in load order
    pub modules: Vec<Rc<Module>>,
    /// the entry module, when it loaded
    pub entry: Option<Rc<Module>>,
    /// the loading and linking diagnostics (§8): a missing module, a cycle, a collision, an unexported name
    pub diags: Vec<Diag>,
}

struct Loader {
    modules: HashMap<PathBuf, Rc<Module>>,
    order: Vec<Rc<Module>>,
    visiting: Vec<PathBuf>,
    diags: Vec<Diag>,
    resolver: Option<Resolver>,
    overrides: HashMap<PathBuf, String>,
}

impl Loader {
    fn report(&mut self, code: &str, message: String) {
        self.diags
            .push(Diag::error(message, String::new(), Some(code)));
    }
    fn report_at(&mut self, code: &str, message: String, loc: Loc) {
        let mut d = Diag::error(message, String::new(), Some(code));
        d.loc = Some(loc);
        self.diags.push(d);
    }
    fn resolve_spec(&mut self, spec: &str, from_dir: &Path) -> Option<PathBuf> {
        if spec.starts_with("./") || spec.starts_with("../") {
            return Some(normalize(&from_dir.join(spec)));
        }
        let Some(resolver) = self.resolver.clone() else {
            self.report(
                "E3010",
                format!("package import \"{spec}\" outside a package (no manifest)"),
            );
            return None;
        };
        match resolver(spec, from_dir) {
            Ok(p) => Some(p),
            Err((code, message)) => {
                self.report(&code, message);
                None
            }
        }
    }
    fn load(&mut self, path: &Path) -> Option<Rc<Module>> {
        let abs = normalize(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        if let Some(m) = self.modules.get(&abs) {
            return Some(m.clone());
        }
        if let Some(ci) = self.visiting.iter().position(|p| *p == abs) {
            let cycle: Vec<String> = self.visiting[ci..]
                .iter()
                .chain(std::iter::once(&abs))
                .map(|p| p.display().to_string())
                .collect();
            self.report(
                "E3007",
                format!("module import cycle: {}", cycle.join(" -> ")),
            );
            return None;
        }
        let src = match self.overrides.get(&abs) {
            Some(s) => s.clone(),
            None => match std::fs::read_to_string(&abs) {
                Ok(s) => s,
                Err(_) => {
                    self.report("E3004", format!("module not found: {}", abs.display()));
                    return None;
                }
            },
        };
        let parsed = parse_source(&src);
        if !parsed.errors.is_empty() {
            let e = &parsed.errors[0];
            self.report_at(
                "E2001",
                format!("{}: {} parse error(s)", abs.display(), parsed.errors.len()),
                Loc {
                    sl: e.0,
                    sc: e.1,
                    el: e.0,
                    ec: e.1 + 1,
                },
            );
            return None;
        }
        let abs_disp = abs.display().to_string();
        let m = init_module(&abs_disp, abs.clone(), parsed.decls, &mut self.diags);
        self.visiting.push(abs.clone());
        let mut targets: HashMap<String, Rc<Module>> = HashMap::new();
        let from_dir = abs.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        for d in &m.decls {
            let from = match &d.body {
                DeclBody::Import { from, .. } | DeclBody::ReExport { from, .. } => from.clone(),
                _ => continue,
            };
            if let Some(t) = self.resolve_spec(&from, &from_dir) {
                if let Some(tm) = self.load(&t) {
                    targets.insert(from, tm);
                }
            }
        }
        self.visiting.pop();
        self.modules.insert(abs, m.clone());
        wire_module(&m, &abs_disp, &targets, &mut self.diags);
        self.order.push(m.clone());
        Some(m)
    }
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn init_module(
    id_display: &str,
    path: PathBuf,
    decls: Vec<Decl>,
    diags: &mut Vec<Diag>,
) -> Rc<Module> {
    let env = Env::new();
    env.load(&decls);
    for n in env.duplicates.borrow().iter() {
        diags.push(Diag::error(
            format!("duplicate name {n} in {id_display}"),
            String::new(),
            Some("E3001"),
        ));
    }
    Rc::new(Module {
        path,
        decls,
        env,
        exports: Rc::new(RefCell::new(HashMap::new())),
    })
}

fn wire_module(
    m: &Rc<Module>,
    id_display: &str,
    targets: &HashMap<String, Rc<Module>>,
    diags: &mut Vec<Diag>,
) {
    let taken = |n: &str| -> bool {
        m.env.type_asts.borrow().contains_key(n)
            || m.env.consts.borrow().contains_key(n)
            || m.env.funcs.borrow().contains_key(n)
            || m.env.diags.borrow().contains_key(n)
            || m.env.inputs.borrow().contains_key(n)
            || m.env.outputs.borrow().iter().any(|(o, _, _)| o == n)
            || m.env.imports.borrow().contains_key(n)
            || m.env.namespaces.borrow().contains_key(n)
    };
    for d in &m.decls {
        match &d.body {
            DeclBody::Import { from, names, ns } => {
                let Some(tm) = targets.get(from) else {
                    continue;
                };
                if let Some(ns) = ns {
                    if taken(ns) {
                        diags.push(Diag::error(
                            format!(
                                "import {ns} collides with an existing binding in {id_display}"
                            ),
                            String::new(),
                            Some("E3006"),
                        ));
                        continue;
                    }
                    m.env
                        .namespaces
                        .borrow_mut()
                        .insert(ns.clone(), (tm.env.clone(), tm.exports.clone()));
                    continue;
                }
                for it in names.iter().flatten() {
                    let local = it.alias.clone().unwrap_or_else(|| it.name.clone());
                    let ex = tm.exports.borrow().get(&it.name).cloned();
                    let Some(ex) = ex else {
                        diags.push(Diag::error(
                            format!("{} does not export {}", tm.path.display(), it.name),
                            String::new(),
                            Some("E3005"),
                        ));
                        continue;
                    };
                    if taken(&local) {
                        diags.push(Diag::error(
                            format!(
                                "import {local} collides with an existing binding in {id_display}"
                            ),
                            String::new(),
                            Some("E3006"),
                        ));
                        continue;
                    }
                    m.env.imports.borrow_mut().insert(local, ex);
                }
            }
            DeclBody::ReExport { from, names } => {
                let Some(tm) = targets.get(from) else {
                    continue;
                };
                for it in names {
                    let ex = tm.exports.borrow().get(&it.name).cloned();
                    match ex {
                        Some(ex) => {
                            m.exports
                                .borrow_mut()
                                .insert(it.alias.clone().unwrap_or_else(|| it.name.clone()), ex);
                        }
                        None => diags.push(Diag::error(
                            format!("{} does not export {}", tm.path.display(), it.name),
                            String::new(),
                            Some("E3005"),
                        )),
                    }
                }
            }
            _ => {}
        }
    }
    for d in &m.decls {
        if !d.exported {
            continue;
        }
        if matches!(
            d.body,
            DeclBody::Unit { .. }
                | DeclBody::Dimension { .. }
                | DeclBody::Import { .. }
                | DeclBody::ReExport { .. }
        ) {
            continue;
        }
        if let Some(n) = d.name() {
            m.exports.borrow_mut().insert(
                n.to_string(),
                Export {
                    env: m.env.clone(),
                    name: n.to_string(),
                },
            );
        }
    }
}

struct PureLinker<'a> {
    by_id: HashMap<String, &'a ModuleUnit>,
    modules: HashMap<String, Rc<Module>>,
    order: Vec<Rc<Module>>,
    visiting: Vec<String>,
    diags: Vec<Diag>,
}

impl<'a> PureLinker<'a> {
    fn visit(&mut self, id: &str) -> Option<Rc<Module>> {
        if let Some(m) = self.modules.get(id) {
            return Some(m.clone());
        }
        if let Some(ci) = self.visiting.iter().position(|p| p == id) {
            let cycle: Vec<&str> = self.visiting[ci..]
                .iter()
                .map(|s| s.as_str())
                .chain(std::iter::once(id))
                .collect();
            self.diags.push(Diag::error(
                format!("module import cycle: {}", cycle.join(" -> ")),
                String::new(),
                Some("E3007"),
            ));
            return None;
        }
        let Some(unit) = self.by_id.get(id).copied() else {
            self.diags.push(Diag::error(
                format!("module not found: {id}"),
                String::new(),
                Some("E3004"),
            ));
            return None;
        };
        let m = init_module(id, PathBuf::from(id), unit.decls.clone(), &mut self.diags);
        self.visiting.push(id.to_string());
        let mut targets: HashMap<String, Rc<Module>> = HashMap::new();
        for d in &m.decls {
            let from = match &d.body {
                DeclBody::Import { from, .. } | DeclBody::ReExport { from, .. } => from.clone(),
                _ => continue,
            };
            if let Some(tm) = self.visit(&from) {
                targets.insert(from, tm);
            }
        }
        self.visiting.pop();
        self.modules.insert(id.to_string(), m.clone());
        wire_module(&m, id, &targets, &mut self.diags);
        self.order.push(m.clone());
        Some(m)
    }
}

/// Pure in-memory linking of module units without filesystem I/O.
pub fn link_modules(units: &[ModuleUnit], entry_id: &str) -> LoadResult {
    let mut by_id = HashMap::new();
    let mut diags = Vec::new();
    for u in units {
        if by_id.insert(u.id.clone(), u).is_some() {
            diags.push(Diag::error(
                format!("duplicate module {}", u.id),
                String::new(),
                Some("E3001"),
            ));
        }
    }
    let mut linker = PureLinker {
        by_id,
        modules: HashMap::new(),
        order: Vec::new(),
        visiting: Vec::new(),
        diags,
    };
    let entry = linker.visit(entry_id);
    if let Some(e) = &entry {
        link_universe(&linker.order, e, &mut linker.diags);
    }
    LoadResult {
        modules: linker.order,
        entry,
        diags: linker.diags,
    }
}

/// `resolver` maps package specifiers to paths (packages, §8.6);
/// `overrides` maps absolute paths to buffer contents (editors)
pub fn load_modules(
    entry: &Path,
    resolver: Option<&Resolver>,
    overrides: Option<&HashMap<PathBuf, String>>,
) -> LoadResult {
    let mut ld = Loader {
        modules: HashMap::new(),
        order: vec![],
        visiting: vec![],
        diags: vec![],
        resolver: resolver.cloned(),
        overrides: overrides.cloned().unwrap_or_default(),
    };
    let entry_m = ld.load(entry);
    if let Some(e) = &entry_m {
        link_universe(&ld.order, e, &mut ld.diags);
    }
    LoadResult {
        modules: ld.order,
        entry: entry_m,
        diags: ld.diags,
    }
}

fn link_universe(mods: &[Rc<Module>], entry: &Rc<Module>, diags: &mut Vec<Diag>) {
    let mut owners: HashMap<String, PathBuf> = HashMap::new();
    for m in mods {
        for d in &m.decls {
            if let DeclBody::Output { name, .. } | DeclBody::Input { name, .. } = &d.body {
                if let Some(prev) = owners.get(name) {
                    if *prev != m.path {
                        diags.push(Diag::error(
                            format!(
                                "root {name} declared in both {} and {}",
                                prev.display(),
                                m.path.display()
                            ),
                            String::new(),
                            Some("E3018"),
                        ));
                    }
                }
                owners.insert(name.clone(), m.path.clone());
            }
        }
    }
    for m in mods {
        for d in &m.decls {
            if !d.exported {
                continue;
            }
            match &d.body {
                DeclBody::Dimension { name, terms } => {
                    for m2 in mods {
                        if Rc::ptr_eq(m2, m) {
                            continue;
                        }
                        let own = m2.decls.iter().any(
                            |x| matches!(&x.body, DeclBody::Dimension { name: n, .. } if n == name),
                        );
                        let has = m2.env.dim_decls.borrow().contains_key(name);
                        if has && !own {
                            continue;
                        }
                        if has {
                            diags.push(Diag::error(
                                format!("dimension {name} redeclared across modules"),
                                String::new(),
                                Some("E3001"),
                            ));
                        } else {
                            m2.env
                                .dim_decls
                                .borrow_mut()
                                .insert(name.clone(), terms.clone());
                        }
                    }
                }
                DeclBody::Unit {
                    name,
                    dim,
                    factor,
                    base,
                } => {
                    for m2 in mods {
                        if Rc::ptr_eq(m2, m) {
                            continue;
                        }
                        let own = m2.decls.iter().any(
                            |x| matches!(&x.body, DeclBody::Unit { name: n, .. } if n == name),
                        );
                        let has = m2.env.unit_decls.borrow().contains_key(name);
                        if has && !own {
                            continue;
                        }
                        if has {
                            diags.push(Diag::error(
                                format!("unit {name} redeclared across modules"),
                                String::new(),
                                Some("E4073"),
                            ));
                        } else {
                            m2.env.unit_decls.borrow_mut().insert(
                                name.clone(),
                                UnitDecl {
                                    dim: dim.clone(),
                                    factor: factor.clone(),
                                    base: base.clone(),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for m in mods {
        if Rc::ptr_eq(m, entry) {
            continue;
        }
        *m.env.registry.borrow_mut() = entry.env.registry.borrow().clone();
        *m.env.roots.borrow_mut() = entry.env.roots.borrow().clone();
        *m.env.diagnostics.borrow_mut() = entry.env.diagnostics.borrow().clone();
    }
}

/// a document bound to an input (§10): `module` is the one declaring the
/// input (the entry when unset)
pub struct Bind {
    /// the module declaring the input, when one does
    pub module: Option<Rc<Module>>,
    /// the input's name
    pub input: String,
    /// the document, as the JSON reader gives it
    pub raw: Value,
}

/// Options for [`run_universe_with_options`].
#[derive(Clone, Default)]
pub struct RunUniverseOptions {
    /// Shared query-engine compiled programs cache reused across runs.
    pub programs: Option<Rc<Programs>>,
    /// Record dependency reads from phase 1 onward.
    pub track: bool,
    /// Collect per-constraint assertion execution traces during validation.
    pub trace_per_constraint: bool,
}

/// Evaluate a universe: bind the documents to their inputs, then every root of
/// every module (§9.2), force, validate; returns the entry's engine and every
/// diagnostic in canonical order.
pub fn run_universe(
    mods: &[Rc<Module>],
    entry: &Rc<Module>,
    binds: Vec<Bind>,
) -> (Rc<Engine>, Vec<Diag>) {
    run_universe_with_options(mods, entry, binds, RunUniverseOptions::default())
}

/// Evaluate a universe with explicit tracking, shared `Programs` cache, and
/// per-constraint trace options.
pub fn run_universe_with_options(
    mods: &[Rc<Module>],
    entry: &Rc<Module>,
    binds: Vec<Bind>,
    options: RunUniverseOptions,
) -> (Rc<Engine>, Vec<Diag>) {
    // the query engine, when selected, evaluates the universe in place of the
    // tree walker (qengine/DESIGN.md); an unhandled form falls back, unless
    // strict mode makes it a hard error
    if crate::pipeline::use_qengine() {
        let m_envs: Vec<Rc<Env>> = mods.iter().map(|m| m.env.clone()).collect();
        let bspecs: Vec<crate::qengine::qeval::BoundSpec> = binds
            .iter()
            .map(|b| crate::qengine::qeval::BoundSpec {
                name: b.input.clone(),
                raw: b.raw.clone(),
                menv: b
                    .module
                    .clone()
                    .unwrap_or_else(|| entry.clone())
                    .env
                    .clone(),
            })
            .collect();
        let qopts = crate::qengine::qeval::QEvalOptions {
            programs: options.programs.clone(),
            track: options.track,
            trace_per_constraint: options.trace_per_constraint,
        };
        match crate::qengine::qeval::run_universe_with_options(
            &m_envs, &entry.env, &bspecs, false, qopts,
        ) {
            Ok((report, eng)) => return (eng, report.diagnostics),
            Err(u) => {
                if crate::pipeline::strict_qengine() {
                    panic!("DECL_QENGINE_STRICT: unhandled form: {}", u.0);
                }
                // else fall back to the tree walker; a fresh evaluation, so the
                // partial round's roots/registry/diagnostics are cleared first
                entry.env.roots_clear();
                entry.env.registry_clear();
                entry.env.diag_set(vec![]);
                // Cached constants may own records from the discarded registry.
                // Recompute them in the fresh universe so they are validated.
                for m in mods {
                    for c in m.env.consts.borrow().values() {
                        c.state.set(false);
                        *c.value.borrow_mut() = Value::Undef;
                    }
                }
            }
        }
    }
    let eng = Engine::evaluate_with_options(
        &entry.env,
        &|eng| {
            for m in mods {
                eng.install_hooks(&m.env, true);
            }
            // bound documents first: an output may read an input (§5.5), and a
            // bound input is a root of the universe (§9.2); unbound inputs with a
            // fallback bind on first demand (§9.4)
            for b in &binds {
                let m = b.module.clone().unwrap_or_else(|| entry.clone());
                let decl = m.env.inputs.borrow().get(&b.input).cloned();
                let Some((ty_ast, _)) = decl else { continue };
                let sc = Scope::new(&b.input, Some(m.env.clone()));
                match m.env.resolve_root_type(&format!("in:{}", b.input), &ty_ast) {
                    Ok(rt) => eng.bind_root(&b.input, RootSrc::Doc(b.raw.clone()), &rt, &sc),
                    Err(e) => entry.env.report(Diag::error(e, b.input.clone(), None)),
                }
            }
            for m in mods {
                let outs = m.env.outputs.borrow().clone();
                for (name, ty_ast, expr) in outs {
                    let sc = Scope::new(&name, Some(m.env.clone()));
                    match m.env.resolve_root_type(&format!("out:{name}"), &ty_ast) {
                        Ok(rt) => eng.bind_root(&name, RootSrc::Expr(&expr), &rt, &sc),
                        Err(e) => entry.env.report(Diag::error(e, name.clone(), None)),
                    }
                }
            }
        },
        EngineEvaluateOptions {
            track: options.track,
            shared_programs: options.programs,
            trace_per_constraint: options.trace_per_constraint,
            ..EngineEvaluateOptions::default()
        },
    );
    eng.validate_all("");
    // §6.7: evaluation- and validation-time diagnostics in (path, id) order
    let diags = sort_diags(entry.env.diagnostics_vec());
    entry.env.diag_set(diags.clone());
    (eng, diags)
}
