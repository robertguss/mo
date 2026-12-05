use mo_base::{DiagBag, SourceMap};
use mo_check::CheckedProgram;
use mo_vm::Image;

use crate::cli::Cli;

pub use mo_test::anchors::{program_has_anchors, service_function};

#[must_use]
pub fn check_anchors(
    image: &Image,
    cli: &Cli,
    sources: &SourceMap,
    program: &CheckedProgram,
    diags: &mut DiagBag,
) -> bool {
    mo_test::anchors::check_anchors(image, cli.limits, sources, program, diags)
}
