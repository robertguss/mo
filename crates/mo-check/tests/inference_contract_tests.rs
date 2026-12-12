#![forbid(unsafe_code)]

use std::borrow::Cow;

use mo_base::{DiagBag, SourceError, SourceMap};
use mo_check::{LoadOptions, check_program, load_bundle_with_library};
use mo_def::ErrorCode;

fn check(source: &str, expected: Option<(ErrorCode, &str)>) -> Result<(), SourceError> {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    sources.add_bytes(b"main.mo", source.as_bytes())?;
    let program = load_bundle_with_library(&mut sources, &LoadOptions::default(), &mut diags)
        .and_then(|modules| check_program(Some(&sources), modules, &mut diags));
    let actual: Vec<_> = diags
        .items()
        .iter()
        .map(|diag| (diag.code, diag.message.as_str_lossy()))
        .collect();
    let expected = expected.map(|(code, message)| (code, Cow::Borrowed(message)));
    assert_eq!(actual, expected.as_slice(), "{source}");
    assert_eq!(program.is_some(), expected.is_none(), "{source}");
    Ok(())
}

fn check_mutations(
    source: &str,
    mutations: &[(&str, &str, ErrorCode, &str)],
) -> Result<(), SourceError> {
    check(source, None)?;
    for &(before, after, code, message) in mutations {
        assert_eq!(source.matches(before).count(), 1, "{before}");
        check(&source.replacen(before, after, 1), Some((code, message)))?;
    }
    Ok(())
}

#[test]
fn builtin_case_constructors_check_named_and_unnamed_fields() -> Result<(), SourceError> {
    check_mutations(
        r#"
module Main

fn query_result() : Sqlite.Rows
  Sqlite.Rows(rows: [[Sqlite.Integer(1)]], columns: ["id"])
end

fn optional() : Option(Int)
  Some(1)
end
"#,
        &[
            (
                r#", columns: ["id"]"#,
                "",
                ErrorCode::DataArguments,
                "the record or case is missing field 'columns'",
            ),
            (
                r#"columns: ["id"]"#,
                "rows: []",
                ErrorCode::DataArguments,
                "a supplied field doesn't match the case",
            ),
            (
                "Some(1)",
                "Some(value: 1)",
                ErrorCode::DataArguments,
                "a supplied field doesn't match the case",
            ),
            (
                r#"columns: ["id"]"#,
                r#"columns: ["id"], extra: []"#,
                ErrorCode::DataArguments,
                "the case hasn't been given every field",
            ),
        ],
    )
}

#[test]
fn functional_updates_require_unique_fields_of_the_record() -> Result<(), SourceError> {
    check_mutations(
        r#"
module Main

struct LabeledEntry(T)
  value: T
  label: Text
end

fn renamed(entry: LabeledEntry(Int)) : LabeledEntry(Int)
  entry with { label: "new" }
end
"#,
        &[
            (
                r#"entry with { label: "new" }"#,
                r#"entry.value with { label: "new" }"#,
                ErrorCode::DataArguments,
                "with updates a record value",
            ),
            (
                r#"label: "new""#,
                r#"caption: "new""#,
                ErrorCode::DataArguments,
                "a supplied field doesn't match the record",
            ),
            (
                r#"label: "new""#,
                r#"label: "new", label: "other""#,
                ErrorCode::DataArguments,
                "a supplied field doesn't match the record",
            ),
        ],
    )
}

#[test]
fn explicit_type_arguments_check_the_generic_signature() -> Result<(), SourceError> {
    check_mutations(
        r#"
module Main

fn identity[T](value: T) : T
  value
end

fn double(value: Int) : Int
  value + value
end

fn apply() : Int
  identity[Int](double(1))
end
"#,
        &[
            (
                "identity[Int]",
                "identity[Int, Text]",
                ErrorCode::TypeArguments,
                "a function's type arguments don't match its type parameters",
            ),
            (
                "identity[Int]",
                "identity[Missing]",
                ErrorCode::TypeName,
                "a type name isn't in scope",
            ),
            (
                "double(1)",
                "double[Int](1)",
                ErrorCode::TypeArguments,
                "this function doesn't take type arguments",
            ),
        ],
    )
}

#[test]
fn overlapping_ability_methods_can_be_disambiguated_by_qualifying_the_call()
-> Result<(), SourceError> {
    check_mutations(
        r#"
module Main

ability Named
  fn label(self: Self) : Text
end

ability Captioned
  fn label(self: Self) : Text
end

fn display[T](value: T) : Text where T: Named + Captioned
  Named.label(value)
end
"#,
        &[(
            "Named.label(value)",
            "value.label()",
            ErrorCode::NameClash,
            "more than one ability constraint defines this dot-call method",
        )],
    )
}

#[test]
fn diverging_branches_preserve_expected_types_and_ambiguous_values_still_fail()
-> Result<(), SourceError> {
    check_mutations(
        r#"
module Main
fn pick(flag: Bool) : Int
  if flag
    return 1
  else
    return 2
  end
end

fn label(flag: Bool) : Text
  case flag
    true: return "yes"
    false: return "no"
  end
end

fn choose(flag: Bool)
  _items = if flag: [1] else: []
end
"#,
        &[(
            "[1]",
            "[]",
            ErrorCode::CannotInfer,
            "no use decides this expression's type",
        )],
    )
}
