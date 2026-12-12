fn parameter_names(module: &str, name: &str) -> &'static str {
    match (module, name) {
        (
            "Int",
            "abs" | "to_decimal" | "to_float" | "to_big" | "to_byte" | "to_char" | "to_text"
            | "seconds" | "milliseconds" | "minutes" | "hours" | "days" | "bit_not"
            | "microseconds",
        ) => "value",
        (
            "Int",
            "min" | "max" | "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "saturating_add"
            | "saturating_sub" | "saturating_mul" | "checked_add" | "checked_sub" | "checked_mul"
            | "bit_and" | "bit_or" | "bit_xor",
        ) => "left right",
        ("Int", "pow") => "base exponent",
        ("Int", "floor_div" | "floor_mod") => "dividend divisor",
        ("Int", "shl" | "shr" | "ushr") => "value bits",
        ("BigInt", "%add" | "%sub" | "%mul" | "%div" | "%rem" | "%compare" | "min" | "max") => {
            "left right"
        }
        ("BigInt", "%neg" | "abs" | "to_int" | "to_text") => "value",
        ("BigInt", "pow") => "base exponent",
        ("BigInt", "floor_div" | "floor_mod") => "dividend divisor",
        ("Byte", "to_int" | "to_text") => "value",
        ("Decimal", "abs" | "floor" | "ceil" | "to_int" | "to_float" | "to_text") => "value",
        ("Decimal", "min" | "max") => "left right",
        ("Decimal", "round" | "to_fixed") => "value places",
        (
            "Float",
            "abs" | "floor" | "ceil" | "round" | "sqrt" | "nan?" | "infinite?" | "to_decimal"
            | "to_text" | "sin" | "cos" | "tan" | "asin" | "acos" | "exp" | "ln" | "log10"
            | "to_int",
        ) => "value",
        ("Float", "atan2") => "y x",
        ("Float", "pow") => "base exponent",
        ("Float", "min" | "max") => "left right",
        ("Text", "%concat" | "%compare") => "left right",
        (
            "Text",
            "byte_count" | "char_count" | "empty?" | "chars" | "bytes" | "lines" | "words" | "trim"
            | "trim_start" | "trim_end" | "ascii_lowercase" | "ascii_uppercase" | "to_int"
            | "to_decimal" | "to_float" | "%quoted" | "to_big",
        ) => "text",
        ("Text", "split" | "split_once" | "rsplit_once") => "text separator",
        ("Text", "starts_with?" | "drop_prefix") => "text prefix",
        ("Text", "ends_with?" | "drop_suffix") => "text suffix",
        ("Text", "contains?" | "find" | "rfind") => "text needle",
        ("Text", "replace") => "text old new",
        ("Text", "repeat") => "text count",
        ("Text", "pad_left" | "pad_right") => "text width",
        ("Text", "from_chars") => "chars",
        ("Text", "%structural") => "value",
        ("Text", "slice") => "text from to",
        (
            "Char",
            "code" | "ascii_digit?" | "ascii_letter?" | "ascii_white_space?" | "ascii_lowercase"
            | "ascii_uppercase" | "to_text" | "%quoted",
        ) => "value",
        ("Bytes", "%compare" | "concat") => "left right",
        ("Bytes", "size" | "decode_utf8" | "to_hex" | "to_base64url" | "to_list" | "empty?") => {
            "bytes"
        }
        ("Bytes", "get") => "bytes index",
        ("Bytes", "slice") => "bytes from to",
        ("Bytes", "join") => "parts",
        ("Bytes", "from_hex" | "from_base64url") => "text",
        ("Bytes", "zeroed") => "size",
        ("Bytes", "from_list") => "items",
        (
            "Bytes",
            "from_u16_be" | "from_u32_be" | "from_i64_be" | "from_u16_le" | "from_u32_le"
            | "from_i64_le" | "from_f32_be" | "from_f32_le" | "from_f64_be" | "from_f64_le",
        ) => "value",
        (
            "Bytes",
            "u16_be_at" | "u32_be_at" | "i64_be_at" | "u16_le_at" | "u32_le_at" | "i64_le_at"
            | "f32_be_at" | "f32_le_at" | "f64_be_at" | "f64_le_at",
        ) => "bytes offset",
        ("Bytes", "compare_slice_at") => "bytes offset length other",
        ("Bytes", "find") => "bytes needle from",
        ("Bytes", "push") => "bytes byte",
        (
            "List",
            "size" | "empty?" | "first" | "last" | "reverse" | "enumerate" | "unique" | "to_set"
            | "sum" | "to_map",
        ) => "items",
        ("List", "get" | "remove_at") => "items index",
        ("List", "append" | "prepend" | "contains?") => "items item",
        ("List", "concat" | "zip") => "left right",
        ("List", "take" | "drop") => "items count",
        ("List", "set") => "items index value",
        ("List", "join") => "items separator",
        ("Map", "%literal_insert" | "set") => "map key value",
        ("Map", "size" | "empty?" | "keys" | "values" | "entries") => "map",
        ("Map", "get" | "has?" | "remove" | "take") => "map key",
        ("Set", "size" | "empty?" | "to_list") => "set",
        ("Set", "has?" | "add" | "remove") => "set item",
        ("Set", "union" | "intersection" | "difference") => "left right",
        ("Range", "to_list") => "range",
        ("Range", "contains?") => "range value",
        ("Time", "checked_add") => "time duration",
        ("Time", "to_text" | "unix_micros") => "time",
        ("Time", "parse") => "text",
        ("Time", "from_unix_micros") => "micros",
        ("Duration", "in_milliseconds" | "in_seconds" | "to_text" | "in_microseconds") => {
            "duration"
        }
        (
            "Unicode16",
            "graphemes" | "display_width" | "normalize_nfc" | "lowercase" | "uppercase",
        ) => "text",
        ("Unicode16", "letter?" | "digit?") => "char",
        ("Crypto", "sha256" | "sha512" | "blake3") => "data",
        ("Crypto", "hmac_sha256" | "hmac_sha1" | "hmac_sha512") => "key data",
        ("Crypto", "constant_time_eq?") => "a b",
        ("Crypto", "seal") => "key nonce plaintext aad",
        ("Crypto", "open") => "key nonce ciphertext aad",
        ("Crypto", "hash_password") => "password salt",
        ("Crypto", "verify_password") => "password encoded",
        ("Crypto", "verify_signature") => "alg public_key message signature",
        ("Crypto", "ed25519_public_key" | "p256_public_key") => "private_key",
        ("Crypto", "ed25519_sign" | "p256_sign") => "private_key message",
        ("Json", "escape_text" | "tokenize") => "text",
        ("Regex", "validate_pattern") => "pattern",
        ("Regex", "match_captures") => "pattern text limit",
        ("Regex", "replace_pattern") => "pattern text literal limit",
        ("Regex", "split_pattern") => "pattern text",
        ("Compress", "gzip" | "deflate" | "zstd_compress") => "bytes",
        ("Compress", "gunzip" | "inflate" | "zstd_decompress") => "bytes max_output_bytes",
        ("Tz", "at_zone") => "zone time",
        ("Tz", "resolve_local_zone") => "zone local_time",
        ("Args", "list") => "args",
        ("Args", "of") => "values",
        ("Env", "get") => "env key",
        ("Env", "of") => "values",
        ("Env", "to_map") => "env",
        ("Console", "print" | "error" | "write" | "write_error") => "console text",
        (
            "Console",
            "read_line" | "printed" | "printed_errors" | "flush" | "isatty?" | "written_bytes",
        ) => "console",
        ("Console", "fake_input") => "lines",
        ("Console", "read_bytes") => "console count",
        ("Console", "write_bytes") => "console bytes",
        ("Console", "fake_bytes") => "bytes",
        (
            "Files",
            "read_text" | "read_bytes" | "remove" | "make_folder" | "list" | "entries" | "exists?"
            | "within" | "open" | "stat" | "remove_folder" | "remove_all",
        ) => "files path",
        ("Files", "write_text" | "append_text") => "files path text",
        ("Files", "read_only") => "files",
        ("Files", "in_memory" | "in_memory_bytes") => "entries",
        ("Files", "write_bytes") => "files path bytes",
        ("Files", "rename") => "files from to",
        ("Files", "read_at") => "file offset count",
        ("Files", "write_at") => "file offset bytes",
        ("Files", "size" | "sync" | "lock_shared" | "lock_exclusive" | "unlock") => "file",
        ("Files", "truncate") => "file size",
        ("Files", "crash") => "files seed",
        ("Files", "temp_folder") => "files prefix",
        (
            "ReadFiles",
            "read_text" | "read_bytes" | "list" | "entries" | "exists?" | "within" | "open"
            | "stat",
        ) => "files path",
        ("Clock", "now" | "monotonic") => "clock",
        ("Clock", "sleep") => "clock duration",
        ("Clock", "fixed") => "time",
        ("Clock", "with_jitter") => "clock seed max_skew",
        ("Random", "int") => "random low high",
        ("Random", "seeded") => "seed",
        ("Network", "connect" | "connect_secure") => "network host port within",
        ("Network", "allow_hosts") => "network hosts",
        ("Network", "fake") => "responses",
        ("Network", "fake_scripted_exchanges") => "exchanges",
        ("Network", "recorded_calls") => "network",
        ("Network", "with_chaos") => "network seed rate_percent",
        ("Network", "connect_unix") => "network files path within",
        ("Connection", "send" | "ws_decode_frame") => "connection bytes",
        ("Connection", "receive") => "connection count",
        ("Connection", "set_timeouts") => "connection idle total",
        ("Connection", "recycle" | "ws_handshake_key") => "connection",
        ("Connection", "ws_encode_frame") => "connection frame",
        ("Sqlite", "open") => "sqlite path",
        ("Sqlite", "run" | "query" | "execute") => "database sql params",
        ("Sqlite", "stats" | "reset_stats") => "database",
        ("Sqlite", "exec_batch") => "database sql",
        ("Sqlite", "with_chaos") => "sqlite seed rate_percent",
        ("Command", "run_exec") => "command program args stdin within",
        ("Command", "within") => "command path",
        ("Command", "allow_programs") => "command programs",
        ("Command", "fake") => "responses",
        ("Command", "allow_loopback") => "command network",
        ("Command", "spawn_exec") => "command program args stdin",
        ("Command", "pid" | "alive?" | "kill" | "close_stdin") => "process",
        ("Command", "wait") => "process within",
        ("Command", "poll_output") => "process max_bytes",
        ("Command", "with_env") => "command env",
        ("Command", "allow_workspace_paths") => "command paths",
        ("Command", "allow_read_path") => "command files path",
        ("Command", "write_stdin") => "process bytes within",
        ("SecureRandom", "bytes") => "random count",
        ("SecureRandom", "seeded") => "seed",
        ("Processes", "spawn" | "spawn_linked") => "processes options run",
        ("Processes", "open_mailbox") => "processes capacity",
        ("Processes", "max_children") => "processes limit",
        ("Processes", "monitor") => "processes mailbox id",
        ("Processes", "demonitor") => "processes monitor",
        ("Processes", "link" | "unlink" | "alive?") => "processes id",
        ("Processes", "stop") => "processes id within",
        ("Processes", "self_id" | "code_upgraded?") => "processes",
        ("Processes", "simulated") => "seed",
        ("Pid", "send") => "pid message",
        ("Pid", "send_wait") => "pid message within",
        ("Pid", "alive?" | "id") => "pid",
        ("Mailbox", "receive" | "receive_signal") => "mailbox within",
        ("Mailbox", "trap_exits") => "mailbox enabled",
        ("Mailbox", "len" | "close") => "mailbox",
        ("Mailbox", "swap") => "mailbox next state",
        ("HttpServer", "allow_bind") => "server host port",
        ("HttpServer", "bind") => "server host port tls max_body_bytes idle_timeout",
        ("HttpServer", "open_fake" | "open_fake_ws") => {
            "server port method path query headers body within"
        }
        ("HttpServer.Listener", "port" | "close") => "listener",
        ("HttpServer.Listener", "accept_spawn") => "listener processes within handler",
        ("HttpServer.Exchange", "read_request" | "body_reader" | "upgrade_ws") => "exchange",
        ("HttpServer.Exchange", "write_response") => "exchange status headers body",
        ("HttpServer.Exchange", "start_stream") => "exchange status headers",
        ("HttpServer.Exchange", "start_sse") => "exchange headers",
        ("HttpServer.BodyReader", "next_chunk") => "reader max_bytes within",
        ("HttpServer.BodyWriter", "write_chunk") => "writer bytes",
        ("HttpServer.BodyWriter", "finish") => "writer",
        ("HttpServer.SseStream", "write_event") => "stream event id data",
        ("HttpServer.SseStream", "ping" | "close") => "stream",
        ("HttpServer.WebSocket", "receive") => "socket within",
        ("HttpServer.WebSocket", "send_text") => "socket text",
        ("HttpServer.WebSocket", "send_bytes" | "ping") => "socket bytes",
        ("HttpServer.WebSocket", "close") => "socket code reason",
        _ => "",
    }
}

pub(super) fn signature(module: &str, name: &str, signature: &str) -> String {
    let mut names = parameter_names(module, name).split_ascii_whitespace();
    let mut depth = 0;
    let mut start = false;
    let mut output = String::new();
    for (index, ch) in signature.char_indices() {
        if start && !ch.is_whitespace() && ch != ')' {
            if let Some(label) = names.next() {
                output.push_str(label);
                output.push_str(": ");
            }
            start = false;
        }
        match ch {
            '(' => {
                depth += 1;
                start = depth == 1 && output == "fn";
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    output.push_str(&signature[index..]);
                    return output;
                }
            }
            ',' if depth == 1 => start = true,
            _ => {}
        }
        output.push(ch);
    }
    output
}

#[test]
fn names_cover_builtin_parameters() {
    for (module, name, sig, params) in mo_def::PRIMS
        .iter()
        .map(|p| (p.module, p.name, p.signature, p.params))
        .chain(
            mo_def::HOSTOPS
                .iter()
                .map(|p| (p.module, p.name, p.signature, p.params)),
        )
    {
        let labels = parameter_names(module, name);
        assert_eq!(
            labels.split_ascii_whitespace().count(),
            params.len(),
            "{module}.{name}"
        );
        let named = signature(module, name, sig);
        let mut original = named.clone();
        for label in labels.split_ascii_whitespace() {
            original = original.replacen(&format!("{label}: "), "", 1);
        }
        assert_eq!(original, sig, "{module}.{name}");
        assert_eq!(
            named.matches(": ").count(),
            sig.matches(": ").count() + params.len(),
            "{module}.{name}"
        );
    }
}
