#![forbid(unsafe_code)]

mod bigint;
mod compiler;
mod control;
mod generate;
mod operations;
mod ownership;
mod prepare;
mod program;
mod registers;
mod types;

#[cfg(test)]
mod tests;

use mo_base::{DiagBag, Diagnostic, Span};
use mo_core::{CoreArena, Program, Services, VerifiedCore, verify_program_services};
use mo_def::ErrorCode;

pub use crate::bigint::{BigIntWorkLimit, convert_bigint};
pub use crate::compiler::CodegenError;

pub fn compile(arena: &CoreArena, core: &Program, diags: &mut DiagBag) -> Option<Vec<u8>> {
    compile_services(arena, core, None, diags)
}

pub fn compile_services(
    arena: &CoreArena,
    core: &Program,
    services: Option<&Services>,
    diags: &mut DiagBag,
) -> Option<Vec<u8>> {
    let verified = verify_program_services(arena, core, services, diags)?;
    compile_verified_services(verified, diags)
}

pub fn compile_verified_services(
    verified: VerifiedCore<'_>,
    diags: &mut DiagBag,
) -> Option<Vec<u8>> {
    match compile_checked(verified.arena(), verified.program(), verified.services()) {
        Ok(bytes) => Some(bytes),
        Err(err) => {
            let label = match &err.function_name {
                Some(name) => format!("{name}: {}", err.reason),
                None => err.reason.to_string(),
            };
            let diag = Diagnostic::new(err.code, err.span, err.message)
                .with_reason(err.reason)
                .with_primary_text(label);
            let _ = diags.push(diag);
            None
        }
    }
}

pub fn compile_checked(
    arena: &CoreArena,
    core: &Program,
    services: Option<&Services>,
) -> Result<Vec<u8>, CodegenError> {
    let mut c = compiler::Compiler::new(arena, core, services);
    let ok = c.declarations()
        && c.setup_globals()
        && c.prepare_bodies()
        && c.entry_valid()
        && c.abilities_valid()
        && c.borrow_infer();
    let bytes = if ok { c.emit_all() } else { None };
    if let Some(out) = bytes {
        return Ok(out);
    }
    let (code, reason) = c
        .error
        .unwrap_or((ErrorCode::CodegenInvalid, "code generation failed"));
    let span = c.span.or(c.declaration).unwrap_or(Span::NONE);
    Err(CodegenError {
        code,
        message: CodegenError::headline_for(code),
        reason,
        function_name: c.current_name,
        span,
    })
}
