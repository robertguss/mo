#![forbid(unsafe_code)]

pub mod ast;
mod comments;
pub mod format;
mod format_doc;
pub mod lexer;
pub mod parser;

#[cfg(test)]
mod tests;

pub use ast::{
    CommentAnchor, CommentId, DURATION_UNITS, Header, ModuleSyntax, NodeId, ParsedHeader,
    SyntaxComment, SyntaxKind, SyntaxNode, SyntaxTree, TextSlice, TokenKind, TreeCompareOptions,
    decode_byte_literal, duration_unit, trees_equal,
};
pub use format::{DisplayWidthFn, FormatError, FormatOptions, format_module};
pub use parser::{
    ParseOptions, parse_fragment, parse_fragment_with_options, parse_module,
    parse_module_with_options, read_header, read_header_with_options,
};
