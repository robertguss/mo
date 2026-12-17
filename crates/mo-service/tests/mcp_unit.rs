#![forbid(unsafe_code)]

use mo_base::{DiagBag, SourceMap};
use mo_heap::saved::encode_value;
use mo_heap::{Heap, Value};
use mo_service::binary::bundle::{BundleFile, write_bundle};
use mo_service::json::{JsonValue, parse_json, parse_json_strict};
use mo_service::mcp::codec::{decode_tool_arguments, encode_value_json, parse_byte_number};
use mo_service::mcp::http::{
    BodyBounds, BodyDecoder, BodyPlan, HeaderLimits, HeaderProblem, body_plan, check_authorities,
    http_response, inspect_request, parse_authority, parse_headers, stream_plan,
};
use mo_service::mcp::jsonrpc::{
    ClientFetchWire, ClientOverviewSource, ClientUpgradeWire, RpcAction, parse_fetch_page_wire,
    parse_overview_source_wire, parse_upgrade_wire, receive_request,
};
use mo_service::mcp::mosv_view::{render_offline_value, render_state_view};
use mo_service::mcp::schema::PreparedCatalog;
use mo_service::upgrade::bundle::compile_bundle_for;

fn compile_demo_service() -> Result<(mo_vm::Image, u32), &'static str> {
    let source = r#"module Main

struct State
  count: Int
  ratio: Float
end

durable actor Demo
  state State = State(count: 0, ratio: 0.0)
  calls bump
end

fn bump(state: State, _now: Time, amount: Byte) : (State, Int)
  next = State(count: state.count + amount.to_int, ratio: state.ratio)
  (next, next.count)
end
"#;
    let (wire, _) = write_bundle(
        "main.mo",
        &[BundleFile {
            path: "main.mo".to_string(),
            content: source.as_bytes().to_vec(),
        }],
    )
    .ok_or("valid bundle")?;
    let mut diags = DiagBag::new();
    let mut sources = SourceMap::new();
    let compiled = compile_bundle_for(
        &wire,
        None,
        None,
        None,
        None,
        [0u8; 32],
        None,
        &mut diags,
        &mut sources,
    )
    .ok_or("demo service compiles")?;
    Ok((compiled.image, compiled.service_idx))
}

#[test]
fn strict_json_rejects_duplicate_keys_leading_zeros_and_excess_depth() {
    assert!(parse_json_strict(r#"{"a":1,"a":2}"#, 128).is_none());
    assert!(parse_json_strict(r#"{"a":{"b":1,"b":2}}"#, 128).is_none());
    assert!(parse_json_strict("01", 128).is_none());
    assert!(parse_json_strict("-01", 128).is_none());
    assert!(parse_json_strict("1 2", 128).is_none());

    let deep_ok = format!("{}{}", "[".repeat(8), "]".repeat(8));
    assert!(parse_json_strict(&deep_ok, 8).is_some());
    assert!(parse_json_strict(&deep_ok, 7).is_none());

    assert_eq!(parse_json("0").expect("0").as_whole_i64(), Some(0));
    assert_eq!(parse_json("-0").expect("-0").as_whole_i64(), None);
    assert_eq!(parse_json("1.0").expect("1.0").as_whole_i64(), None);
    assert_eq!(parse_json("1e2").expect("1e2").as_whole_i64(), None);

    let a = parse_json(r#"{"x":1,"y":[1,2]}"#).expect("object a");
    let b = parse_json(r#"{"y":[1,2],"x":1}"#).expect("object b");
    let c = parse_json(r#"{"y":[2,1],"x":1}"#).expect("object c");
    assert!(a.equal_unordered(&b));
    assert!(!a.equal_unordered(&c));
}

#[test]
fn http_header_authority_and_policy_boundaries() {
    assert!(parse_authority("127.0.0.1:8080").is_some());
    assert!(parse_authority("[::1]:8080").is_some());
    assert!(parse_authority("bad host:80").is_none());
    assert!(check_authorities(&["127.0.0.1:8080".to_string()]));
    assert!(!check_authorities(&["http://127.0.0.1:8080".to_string()]));

    assert_eq!(
        parse_headers(
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:80\r\n",
            HeaderLimits::default()
        ),
        Err(HeaderProblem::Incomplete)
    );
    assert_eq!(
        parse_headers(
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:80\r\n\r\n",
            HeaderLimits {
                bytes: 16,
                ..HeaderLimits::default()
            }
        ),
        Err(HeaderProblem::TooLarge)
    );
    assert_eq!(
        parse_headers(
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:80\r\nX-A: 1\r\n\r\n",
            HeaderLimits {
                fields: 1,
                ..HeaderLimits::default()
            }
        ),
        Err(HeaderProblem::TooLarge)
    );

    let authorities = vec!["127.0.0.1:8080".to_string()];

    let old_ver = b"POST /mcp HTTP/1.0\r\nHost: 127.0.0.1:8080\r\n\r\n";
    let head = parse_headers(old_ver, HeaderLimits::default()).expect("head");
    assert_eq!(inspect_request(old_ver, &head, &authorities), Err(505));

    let bad_host = b"POST /mcp HTTP/1.1\r\nHost: evil.example:8080\r\n\r\n";
    let head = parse_headers(bad_host, HeaderLimits::default()).expect("head");
    assert_eq!(inspect_request(bad_host, &head, &authorities), Err(421));

    let bad_origin =
        b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nOrigin: http://evil.example\r\n\r\n";
    let head = parse_headers(bad_origin, HeaderLimits::default()).expect("head");
    assert_eq!(inspect_request(bad_origin, &head, &authorities), Err(403));

    let wrong_path = b"POST /other HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n";
    let head = parse_headers(wrong_path, HeaderLimits::default()).expect("head");
    assert_eq!(inspect_request(wrong_path, &head, &authorities), Err(404));

    let smuggle = concat!(
        "POST /mcp HTTP/1.1\r\n",
        "Host: 127.0.0.1:8080\r\n",
        "Accept: application/json, text/event-stream\r\n",
        "Content-Type: application/json\r\n",
        "Content-Length: 2\r\n",
        "Transfer-Encoding: chunked\r\n\r\n"
    )
    .as_bytes();
    let head = parse_headers(smuggle, HeaderLimits::default()).expect("head");
    assert_eq!(body_plan(smuggle, &head, 1024), BodyPlan::Reject(400));

    let bad_ct = concat!(
        "POST /mcp HTTP/1.1\r\n",
        "Host: 127.0.0.1:8080\r\n",
        "Accept: application/json, text/event-stream\r\n",
        "Content-Type: text/plain\r\n",
        "Content-Length: 2\r\n\r\n"
    )
    .as_bytes();
    let head = parse_headers(bad_ct, HeaderLimits::default()).expect("head");
    assert_eq!(body_plan(bad_ct, &head, 1024), BodyPlan::Reject(415));

    let bad_expect = concat!(
        "POST /mcp HTTP/1.1\r\n",
        "Host: 127.0.0.1:8080\r\n",
        "Accept: application/json, text/event-stream\r\n",
        "Content-Type: application/json\r\n",
        "Expect: 999-unknown\r\n",
        "Content-Length: 2\r\n\r\n"
    )
    .as_bytes();
    let head = parse_headers(bad_expect, HeaderLimits::default()).expect("head");
    assert_eq!(body_plan(bad_expect, &head, 1024), BodyPlan::Reject(417));

    let valid_stream = concat!(
        "GET /mcp HTTP/1.1\r\n",
        "Host: 127.0.0.1:8080\r\n",
        "Accept: text/event-stream\r\n",
        "MCP-Protocol-Version: 2025-11-25\r\n\r\n"
    )
    .as_bytes();
    let head = parse_headers(valid_stream, HeaderLimits::default()).expect("head");
    assert_eq!(stream_plan(valid_stream, &head), 0);

    let bad_stream = concat!(
        "GET /mcp HTTP/1.1\r\n",
        "Host: 127.0.0.1:8080\r\n",
        "Accept: application/json\r\n",
        "MCP-Protocol-Version: 2025-11-25\r\n\r\n"
    )
    .as_bytes();
    let head = parse_headers(bad_stream, HeaderLimits::default()).expect("head");
    assert_eq!(stream_plan(bad_stream, &head), 406);
}

#[test]
fn body_decoder_handles_byte_by_byte_chunks_and_enforces_limits() {
    let chunked_wire = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n";
    let mut decoder = BodyDecoder::chunked();
    let mut out = Vec::new();
    for byte in chunked_wire {
        let res = decoder.feed(&[*byte], BodyBounds::default(), &mut out);
        assert!(res.is_ok());
    }
    assert!(decoder.is_complete());
    assert_eq!(out, b"hello world");

    let mut fixed_over = BodyDecoder::fixed(10);
    let mut buf = Vec::new();
    let small = BodyBounds {
        body: 8,
        ..BodyBounds::default()
    };
    assert_eq!(fixed_over.feed(b"1234567890", small, &mut buf), Err(413));

    let mut chunk_cap = BodyDecoder::chunked();
    let mut buf = Vec::new();
    let one_chunk = BodyBounds {
        chunks: 1,
        ..BodyBounds::default()
    };
    assert_eq!(
        chunk_cap.feed(b"1\r\na\r\n1\r\nb\r\n0\r\n\r\n", one_chunk, &mut buf),
        Err(413)
    );
}

#[test]
fn jsonrpc_envelope_node_limits_and_client_wire_parsers() {
    let (image, service_idx) = compile_demo_service().expect("demo service");
    let catalog = PreparedCatalog::prepare_service(image.file(), service_idx, 64 * 1024)
        .expect("prepared catalog");

    assert!(matches!(
        receive_request(
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            Some("2025-11-25"),
            &catalog,
            "test",
            false,
        ),
        RpcAction::Reply { status: 400, ref body } if body.contains("batches are not supported")
    ));

    assert!(matches!(
        receive_request(
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
            Some("2025-11-25"),
            &catalog,
            "test",
            false,
        ),
        RpcAction::Reply { status: 400, ref body } if body.contains("-32700")
    ));

    let too_many_nodes = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"a":[{}]}}}}"#,
        vec!["0"; 70].join(",")
    );
    assert!(matches!(
        receive_request(&too_many_nodes, Some("2025-11-25"), &catalog, "test", false),
        RpcAction::Reply { status: 413, .. }
    ));

    let wrap = |json: &str| String::from_utf8(http_response(200, json)).expect("utf-8 wire");
    let rate_limit_wire = wrap(
        r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"slow down"}],"structuredContent":{"error":{"kind":"runtime","code":"rate_limited","effect":"none"}}}}"#,
    );
    assert!(matches!(
        parse_fetch_page_wire(&rate_limit_wire),
        Some(ClientFetchWire::RateLimited)
    ));
    assert!(matches!(
        parse_upgrade_wire(&rate_limit_wire),
        Some(ClientUpgradeWire::RateLimited)
    ));
    assert_eq!(
        parse_overview_source_wire(&rate_limit_wire),
        Some(ClientOverviewSource::RateLimited)
    );

    let replaced_wire = wrap(
        r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"gone"}],"structuredContent":{"value":{"error":"export_replaced"}}}}"#,
    );
    assert!(matches!(
        parse_fetch_page_wire(&replaced_wire),
        Some(ClientFetchWire::Error(ref code)) if code == "export_replaced"
    ));

    let bad_next_wire = wrap(
        r#"{"jsonrpc":"2.0","id":1,"result":{"isError":false,"content":[{"type":"text","text":"ok"}],"structuredContent":{"value":{"kind":"state","version":1,"export":"e1","sequence":"1","encoded_sequence":"1","offset":0,"length":4,"total":8,"pages":2,"checksum":"abcd","digest":null,"base64":"AAAA","next":{"kind":"state","export":"e1","offset":999}}}}}"#,
    );
    assert!(parse_fetch_page_wire(&bad_next_wire).is_none());

    let good_page_wire = wrap(
        r#"{"jsonrpc":"2.0","id":1,"result":{"isError":false,"content":[{"type":"text","text":"ok"}],"structuredContent":{"value":{"kind":"state","version":1,"export":"e1","sequence":"1","encoded_sequence":"1","offset":0,"length":4,"total":8,"pages":2,"checksum":"abcd","digest":null,"base64":"AAAA","next":{"kind":"state","export":"e1","offset":4}}}}}"#,
    );
    assert!(matches!(
        parse_fetch_page_wire(&good_page_wire),
        Some(ClientFetchWire::Page(ref page))
            if page.export == "e1" && page.offset == "0" && page.length == "4"
    ));
}

#[test]
fn codec_byte_number_and_mosv_view_navigation_and_budget() {
    assert_eq!(parse_byte_number(b"0"), Some(0));
    assert_eq!(parse_byte_number(b"-0"), Some(0));
    assert_eq!(parse_byte_number(b"255"), Some(255));
    assert_eq!(parse_byte_number(b"1e2"), Some(100));
    assert_eq!(parse_byte_number(b"2.55e2"), Some(255));
    assert_eq!(parse_byte_number(b"256"), None);
    assert_eq!(parse_byte_number(b"-1"), None);
    assert_eq!(parse_byte_number(b"1.5"), None);

    let (image, service_idx) = compile_demo_service().expect("demo service");
    let file = image.file();
    let svc = &file.services[service_idx as usize];
    let heap = Heap::new(1024 * 1024);

    let args = parse_json(r#"{"amount":1e2}"#).expect("args");
    let decoded = decode_tool_arguments(file, svc, 0, &args, &heap);
    assert!(matches!(decoded, Ok(ref vals) if matches!(vals.as_slice(), [Value::Byte(100)])));

    let bad_args = parse_json(r#"{"amount":256}"#).expect("bad args");
    assert!(decode_tool_arguments(file, svc, 0, &bad_args, &heap).is_err());

    let state_fields = vec![Value::Int(42), Value::Float(f64::NAN)];
    let rec_val = if let Some(layout) = file.types.find_record_layout(svc.state_type) {
        heap.construct(&file.types, layout, state_fields)
            .expect("record alloc")
    } else {
        heap.make_case(&file.types, svc.state_type, 0, state_fields)
            .expect("struct alloc")
    };
    let encoded_json = encode_value_json(&file.types, svc, svc.state_type, &rec_val);
    assert!(encoded_json.is_ok());

    let mut saved = Vec::new();
    encode_value(&file.types, svc.state_type, &rec_val, &mut saved).expect("MOSV encode");

    let offline = render_offline_value(&saved, 4096);
    assert!(offline.contains("\"count\":\"42\""));
    assert!(offline.contains("\"ratio\":\"NaN\""));

    let nav = render_state_view(&saved, &[JsonValue::string("count")], 4096, 7).to_compact_json();
    assert!(nav.contains("\"state\":\"42\""));
    assert!(nav.contains("\"complete\":true"));
    assert!(nav.contains("\"encoded_sequence\":\"7\""));

    let missing =
        render_state_view(&saved, &[JsonValue::string("nope")], 4096, 7).to_compact_json();
    assert!(missing.contains("path not found"));
    assert!(missing.contains("\"complete\":false"));

    assert_eq!(render_offline_value(b"BAD!", 4096), "");
}
