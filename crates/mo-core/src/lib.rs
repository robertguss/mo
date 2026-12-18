#![forbid(unsafe_code)]

pub mod check;
pub mod ir;
pub mod metadata;
#[cfg(any(feature = "codec-parse", test))]
pub mod parser;
pub mod printer;

#[cfg(test)]
mod tests;

pub use check::{
    VerifiedCore, check_program, check_program_services, check_program_with_scratch_limit,
    verify_program_services,
};
pub use ir::*;
pub use metadata::metadata_valid;
pub use mo_def::MO_CORE_TEXT_VERSION;
#[cfg(any(feature = "codec-parse", test))]
pub use parser::{
    detect_kind, parse_document, parse_document_with_scratch_limit, parse_program, parse_run,
};
pub use printer::{CorePrintError, print_document, print_program, print_run};
