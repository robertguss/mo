#![forbid(unsafe_code)]

use std::borrow::Cow;

use mo_base::{DiagBag, SourceError, SourceMap};
use mo_check::{LoadOptions, check_program, load_bundle_with_library};
use mo_def::ErrorCode;

const WIRE_TYPES_API: &str = r#"
module Main
use Api

struct ItemData
  title: Text
end

struct CallbackData
  callback: fn(Int) : Int
end

enum CallbackError
  CannotEncode(callback: fn(Int) : Int)
end

api
  get "/items/:id" fetch_item
  put "/items/:id" replace_item
  delete "/items/:id" delete_item
  get "/preview" preview
end

fn fetch_item(id: Decimal, _threshold: Float, _page: Option(Int)) : Result(ItemData, Api.Response)
  Ok(ItemData(title: id.to_text))
end

fn replace_item(_req: Api.Request, id: Decimal, _dry_run: Option(Bool), _input: ItemData) : Result(Api.Response, Api.Response)
  Ok(Api.text_response(200, id.to_text))
end

fn delete_item(id: Decimal, _force: Bool) : Result(Unit, Api.Response)
  _ = id
  Ok(Unit)
end

fn preview() : Api.Response
  Api.text_response(200, "preview")
end

fn result_callback() : Result(CallbackData, Api.Response)
  Ok(callback_response())
end

fn callback_response() : CallbackData
  CallbackData(callback: fn(n) n end)
end
"#;

fn check_wire_types(source: &str, expected: Option<(ErrorCode, &str)>) -> Result<(), SourceError> {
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

fn check_wire_type_mutations(cases: &[(&str, &str, ErrorCode, &str)]) -> Result<(), SourceError> {
    for &(before, after, code, message) in cases {
        assert_eq!(WIRE_TYPES_API.matches(before).count(), 1, "{before}");
        check_wire_types(
            &WIRE_TYPES_API.replacen(before, after, 1),
            Some((code, message)),
        )?;
    }
    Ok(())
}

#[test]
fn accepts_typed_paths_queries_bodies_and_response_variants() -> Result<(), SourceError> {
    check_wire_types(WIRE_TYPES_API, None)
}

#[test]
fn route_signatures_distinguish_path_scalars_queries_requests_and_json_bodies()
-> Result<(), SourceError> {
    check_wire_type_mutations(&[
        (
            "fetch_item(id: Decimal",
            "fetch_item(id: Float",
            ErrorCode::ApiRoute,
            "an api path parameter must be Int, Byte, BigInt, Decimal, Bool or Text",
        ),
        (
            "_threshold: Float",
            "_threshold: ItemData",
            ErrorCode::ApiRoute,
            "a GET or DELETE route parameter must be a path or scalar query parameter",
        ),
        (
            "_force: Bool",
            "_force: Option(ItemData)",
            ErrorCode::ApiRoute,
            "a GET or DELETE route parameter must be a path or scalar query parameter",
        ),
        (
            "_req: Api.Request, id:",
            "_req: Api.Request, _second: Api.Request, id:",
            ErrorCode::ApiRoute,
            "an api route handler takes Request twice",
        ),
        (
            "_input: ItemData)",
            "_input: ItemData, _metadata: ItemData)",
            ErrorCode::ApiRoute,
            "an api route handler takes more than one JSON body",
        ),
        (
            "_input: ItemData)",
            "_input: CallbackData)",
            ErrorCode::ApiRoute,
            "an api request body parameter lacks the Json ability",
        ),
    ])
}

#[test]
fn route_signatures_require_json_replies_and_structured_errors() -> Result<(), SourceError> {
    check_wire_type_mutations(&[
        (
            r#"get "/preview" preview"#,
            r#"get "/preview" callback_response"#,
            ErrorCode::ApiRoute,
            "an api route return type lacks the Json ability",
        ),
        (
            r#"get "/preview" preview"#,
            r#"get "/preview" result_callback"#,
            ErrorCode::ApiRoute,
            "an api route return type lacks the Json ability",
        ),
        (
            "Result(Unit, Api.Response)",
            "Result(Unit, ItemData)",
            ErrorCode::ApiStatus,
            "an api error type must be a concrete enum or Response",
        ),
        (
            "Result(Unit, Api.Response)",
            "Result(Unit, CallbackError)",
            ErrorCode::ApiStatus,
            "an api error enum lacks the Json ability",
        ),
    ])
}
