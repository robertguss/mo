use mo_base::{DiagBag, SourceMap, Span};
use mo_check::load::{SyntaxCache, load_program_for_ide};
use mo_check::{
    CheckOptions, CheckedBindingId, CheckedBody, CheckedProgram, LibraryMode, LoadOptions,
    ModuleId, ModuleSet, SymRef, check_program, check_program_with_options,
    default_embedded_library,
};
use mo_core::check_program_services;
use mo_def::limits::MO_CLI_CHECK_SIZE;
use mo_lower::lower_services;

use crate::execute::run_on_source_stack;
use crate::fs_util::bytes_to_path;
use crate::identity::default_library_root;
use crate::index::format_source_type;

pub struct Analysis {
    pub sources: SourceMap,
    pub diags: DiagBag,
    pub program: Option<CheckedProgram>,
}

fn modules_have_specs(modules: &ModuleSet) -> bool {
    modules.modules.iter().filter(|m| !m.library).any(|m| {
        let tree = &m.syntax.tree;
        (0..tree.node_count()).any(|id| {
            matches!(
                tree.node(mo_syntax::NodeId(id as u32)).kind,
                mo_syntax::SyntaxKind::Examples
                    | mo_syntax::SyntaxKind::Promise
                    | mo_syntax::SyntaxKind::Test
            )
        })
    })
}

fn load_options(library: Option<&[u8]>) -> LoadOptions {
    LoadOptions {
        library: match library {
            Some(dir) => LibraryMode::Directory(bytes_to_path(dir).into_owned()),
            None => LibraryMode::Embedded {
                library: default_embedded_library(),
                entry_root: default_library_root(),
            },
        },
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    }
}

#[derive(Default)]
pub struct WorkspaceCache {
    syntax: SyntaxCache,
}

impl WorkspaceCache {
    #[must_use]
    pub fn analyze(
        &mut self,
        entry: &[u8],
        library: Option<&[u8]>,
        overlay: &[(Vec<u8>, Vec<u8>)],
    ) -> Analysis {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let options = load_options(library);
        let program = run_on_source_stack(|| {
            let modules = load_program_for_ide(
                &mut sources,
                entry,
                &options,
                overlay,
                &mut diags,
                &mut self.syntax,
            )?;
            check_program_with_options(
                Some(&sources),
                modules,
                &mut diags,
                CheckOptions { ide_mode: true },
            )
        })
        .ok()
        .flatten();
        Analysis {
            sources,
            diags,
            program,
        }
    }

    pub(crate) fn analyze_with_specs(
        &mut self,
        entry: &[u8],
        library: Option<&[u8]>,
        overlay: &[(Vec<u8>, Vec<u8>)],
    ) -> Analysis {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let options = load_options(library);
        let Some(modules) = run_on_source_stack(|| {
            load_program_for_ide(
                &mut sources,
                entry,
                &options,
                overlay,
                &mut diags,
                &mut self.syntax,
            )
        })
        .ok()
        .flatten() else {
            diags.sort();
            return Analysis {
                sources,
                diags,
                program: None,
            };
        };
        if !diags.has_any() && modules_have_specs(&modules) {
            let program = run_on_source_stack(|| {
                let program = check_program(Some(&sources), modules, &mut diags)?;
                if diags.has_any() {
                    return None;
                }
                if let Some(lowered) = lower_services(&program, Some(&sources), &mut diags)
                    && !diags.has_any()
                {
                    let services =
                        (!lowered.services.items.is_empty()).then_some(&lowered.services);
                    let _ = check_program_services(
                        &lowered.arena,
                        &lowered.program,
                        services,
                        &mut diags,
                    );
                }
                Some(program)
            })
            .ok()
            .flatten();
            diags.sort();
            if program.is_some() {
                return Analysis {
                    sources,
                    diags,
                    program,
                };
            }
            let partial = self.analyze(entry, library, overlay);
            return Analysis { diags, ..partial };
        }
        let program = run_on_source_stack(|| {
            check_program_with_options(
                Some(&sources),
                modules,
                &mut diags,
                CheckOptions { ide_mode: true },
            )
        })
        .ok()
        .flatten();
        diags.sort();
        Analysis {
            sources,
            diags,
            program,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Symbol(SymRef),
    Local(usize, CheckedBindingId),
}

pub(crate) struct Hit {
    pub span: Span,
    pub ty: String,
    pub type_id: Option<mo_check::TypeId>,
    pub definition: Option<Span>,
    target: Option<Target>,
}

impl Hit {
    pub(crate) fn symbol(&self) -> Option<SymRef> {
        match self.target {
            Some(Target::Symbol(symbol)) => Some(symbol),
            None | Some(Target::Local(_, _)) => None,
        }
    }

    pub(crate) fn has_binding_named(&self, program: &CheckedProgram, name: &str) -> bool {
        if let Some(Target::Local(owner, _)) = self.target {
            return bodies(program)[owner]
                .1
                .bindings
                .iter()
                .any(|binding| binding.name == name);
        }
        false
    }
}

fn bodies(program: &CheckedProgram) -> Vec<(ModuleId, &CheckedBody)> {
    let mut out = Vec::new();
    for function in &program.functions {
        out.push((function.symbol.module, &function.body));
    }
    for constant in &program.constants {
        out.push((constant.symbol.module, &constant.initializer));
    }
    for spec in &program.specs {
        out.push((spec.module, &spec.body));
    }
    for service in &program.services {
        out.push((service.module, &service.initializer));
        for promise in &service.promises {
            out.push((service.module, &promise.spec.body));
        }
    }
    out
}

fn contains(span: Span, file: u32, offset: u32) -> bool {
    span.file == file && span.start <= offset && offset < span.end.max(span.start + 1)
}

pub(crate) fn type_text(program: &CheckedProgram, ty: mo_check::TypeId) -> String {
    let mut out = String::new();
    format_source_type(program, ty, &mut out);
    out
}

fn target_definition(program: &CheckedProgram, target: Target) -> Span {
    match target {
        Target::Symbol(symbol) => program.interfaces.symbol(symbol).name_span,
        Target::Local(body, binding) => bodies(program)[body].1.binding(binding).span,
    }
}

pub(crate) fn hit_at(analysis: &Analysis, file: u32, offset: u32) -> Option<Hit> {
    let program = analysis.program.as_ref()?;
    let mut best: Option<Hit> = None;
    let mut offer = |span: Span, ty: Option<mo_check::TypeId>, target: Option<Target>| {
        if contains(span, file, offset) && best.as_ref().is_none_or(|b| span.len() < b.span.len()) {
            best = Some(Hit {
                span,
                type_id: ty,
                ty: ty.map(|t| type_text(program, t)).unwrap_or_default(),
                definition: target.map(|t| target_definition(program, t)),
                target,
            });
        }
    };
    for (index, (module, body)) in bodies(program).into_iter().enumerate() {
        let tree = &program.modules.module(module).syntax.tree;
        for expression in &body.items {
            let target = expression
                .binding
                .map(|binding| Target::Local(index, binding))
                .or_else(|| expression.symbol.map(Target::Symbol));
            offer(
                tree.node(expression.syntax).span,
                Some(expression.ty),
                target,
            );
        }
        for (id, binding) in body.bindings.iter().enumerate() {
            let target = Target::Local(index, CheckedBindingId(id as u32));
            offer(binding.span, Some(binding.ty), Some(target));
        }
    }
    for module in &program.modules.modules {
        for (index, symbol) in program
            .interfaces
            .scope(module.id)
            .symbols
            .iter()
            .enumerate()
        {
            let target = Target::Symbol(SymRef::new(module.id, mo_check::SymIdx(index as u32)));
            offer(symbol.name_span, None, Some(target));
        }
    }
    best
}

pub(crate) fn references(analysis: &Analysis, hit: &Hit) -> Vec<Span> {
    let (Some(program), Some(target)) = (analysis.program.as_ref(), hit.target) else {
        return Vec::new();
    };
    let mut out = vec![target_definition(program, target)];
    for (index, (module, body)) in bodies(program).into_iter().enumerate() {
        let tree = &program.modules.module(module).syntax.tree;
        for expression in &body.items {
            let names = match target {
                Target::Symbol(symbol) => expression.symbol == Some(symbol),
                Target::Local(owner, binding) => {
                    owner == index && expression.binding == Some(binding)
                }
            };
            let span = tree.node(expression.syntax).span;
            if names && !out.contains(&span) {
                out.push(span);
            }
        }
    }
    let encloses = |outer: &Span, inner: &Span| {
        outer.file == inner.file
            && outer.start <= inner.start
            && inner.end <= outer.end
            && outer != inner
    };
    let narrowest = |span: &Span| !out.iter().any(|other| encloses(span, other));
    out.iter().copied().filter(narrowest).collect()
}

pub(crate) fn file_index(sources: &SourceMap, path: &std::path::Path) -> Option<u32> {
    (0..sources.len()).find(|&index| {
        sources
            .get(index)
            .and_then(|file| std::fs::canonicalize(bytes_to_path(file.path_bytes())).ok())
            .is_some_and(|real| real == path)
    })
}
