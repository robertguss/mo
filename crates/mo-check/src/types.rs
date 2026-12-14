use std::collections::HashMap;

use mo_def::limits::MO_LIMIT_TYPE_PARAMETERS;

use crate::ids::{ModuleId, NativeSigId, SymRef, TypeId};

pub const CAPABILITY_NAMES: [&str; 27] = [
    "Args",
    "Env",
    "Console",
    "Files",
    "ReadFiles",
    "Clock",
    "Random",
    "Network",
    "Connection",
    "Sqlite",
    "Sqlite.Database",
    "Command",
    "SecureRandom",
    "Files.File",
    "Command.Process",
    "Processes",
    "Pid",
    "Mailbox",
    "MonitorRef",
    "ProcessId",
    "HttpServer",
    "HttpServer.Listener",
    "HttpServer.Exchange",
    "HttpServer.BodyReader",
    "HttpServer.BodyWriter",
    "HttpServer.SseStream",
    "HttpServer.WebSocket",
];

#[must_use]
pub fn is_capability_name(name: &str) -> bool {
    CAPABILITY_NAMES.contains(&name)
}

#[must_use]
pub fn capability_allowed<S: AsRef<str>>(allowed: &[S], capability: &str) -> bool {
    if capability == "Files.File" {
        return allowed
            .iter()
            .any(|name| matches!(name.as_ref(), "Files.File" | "Files" | "ReadFiles"));
    }
    let opener = match capability {
        "Connection" => "Network",
        "Pid" | "Mailbox" | "MonitorRef" | "ProcessId" => "Processes",
        "ReadFiles" => "Files",
        other => other.split('.').next().unwrap_or(other),
    };
    allowed
        .iter()
        .any(|name| name.as_ref() == capability || name.as_ref() == opener)
}

pub const BUILTIN_TYPES: [(&str, u32); 41] = [
    ("Bool", 0),
    ("Int", 0),
    ("BigInt", 0),
    ("Byte", 0),
    ("Decimal", 0),
    ("Float", 0),
    ("Text", 0),
    ("Char", 0),
    ("Bytes", 0),
    ("Unit", 0),
    ("List", 1),
    ("Map", 2),
    ("Set", 1),
    ("Range", 0),
    ("Time", 0),
    ("Duration", 0),
    ("Option", 1),
    ("Result", 2),
    ("Ordering", 0),
    ("Args", 0),
    ("Env", 0),
    ("Console", 0),
    ("Files", 0),
    ("ReadFiles", 0),
    ("Clock", 0),
    ("Random", 0),
    ("SecureRandom", 0),
    ("FileError", 0),
    ("Entry", 0),
    ("EntryKind", 0),
    ("SimulationError", 0),
    ("Network", 0),
    ("Connection", 0),
    ("NetworkError", 0),
    ("Sqlite", 0),
    ("SqliteError", 0),
    ("Processes", 0),
    ("Pid", 1),
    ("Mailbox", 1),
    ("MonitorRef", 0),
    ("ProcessId", 0),
];

#[must_use]
pub fn builtin_type_arity(name: &[u8]) -> Option<(&'static str, u32)> {
    for &(ty_name, arity) in &BUILTIN_TYPES {
        if ty_name.as_bytes() == name {
            return Some((ty_name, arity));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinCase {
    pub name: &'static str,
    pub ty: &'static str,
    pub key: u32,
    pub first_key: u32,
    pub cases: u32,
    pub parameters: u32,
    pub count: u32,
    pub parameter: u32,
    pub fields: &'static [Option<&'static str>],
    pub module: Option<&'static str>,
}

const INBOX_ITEM_KEY: u32 = 142;

const fn process_case(
    ty: &'static str,
    name: &'static str,
    first_key: u32,
    offset: u32,
    cases: u32,
    count: u32,
    fields: &'static [Option<&'static str>],
) -> BuiltinCase {
    BuiltinCase {
        name,
        ty,
        key: first_key + offset,
        first_key,
        cases,
        parameters: if first_key == INBOX_ITEM_KEY { 1 } else { 0 },
        count,
        parameter: 0,
        fields,
        module: Some("Process"),
    }
}

const fn http_server_case(
    ty: &'static str,
    name: &'static str,
    first_key: u32,
    offset: u32,
    cases: u32,
    count: u32,
    fields: &'static [Option<&'static str>],
) -> BuiltinCase {
    BuiltinCase {
        name,
        ty,
        key: first_key + offset,
        first_key,
        cases,
        parameters: 0,
        count,
        parameter: 0,
        fields,
        module: Some("HttpServer"),
    }
}

impl BuiltinCase {
    #[must_use]
    pub const fn is_unnamed(&self) -> bool {
        self.count != 0 && (self.fields.is_empty() || self.fields[0].is_none())
    }
}

const fn stdlib_case(
    module: &'static str,
    ty: &'static str,
    name: &'static str,
    first_key: u32,
    offset: u32,
    cases: u32,
    fields: &'static [Option<&'static str>],
) -> BuiltinCase {
    BuiltinCase {
        name,
        ty,
        key: first_key + offset,
        first_key,
        cases,
        parameters: 0,
        count: fields.len() as u32,
        parameter: 0,
        fields,
        module: Some(module),
    }
}

pub const BUILTIN_CASES: &[BuiltinCase] = &[
    BuiltinCase {
        name: "Unit",
        ty: "Unit",
        key: 6,
        first_key: 6,
        cases: 1,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "None",
        ty: "Option",
        key: 8,
        first_key: 8,
        cases: 2,
        parameters: 1,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Some",
        ty: "Option",
        key: 9,
        first_key: 8,
        cases: 2,
        parameters: 1,
        count: 1,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Ok",
        ty: "Result",
        key: 10,
        first_key: 10,
        cases: 2,
        parameters: 2,
        count: 1,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Error",
        ty: "Result",
        key: 11,
        first_key: 10,
        cases: 2,
        parameters: 2,
        count: 1,
        parameter: 1,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Less",
        ty: "Ordering",
        key: 12,
        first_key: 12,
        cases: 3,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Equal",
        ty: "Ordering",
        key: 13,
        first_key: 12,
        cases: 3,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Greater",
        ty: "Ordering",
        key: 14,
        first_key: 12,
        cases: 3,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "File",
        ty: "EntryKind",
        key: 15,
        first_key: 15,
        cases: 4,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Folder",
        ty: "EntryKind",
        key: 16,
        first_key: 15,
        cases: 4,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Link",
        ty: "EntryKind",
        key: 17,
        first_key: 15,
        cases: 4,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "Other",
        ty: "EntryKind",
        key: 18,
        first_key: 15,
        cases: 4,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "NotFound",
        ty: "FileError",
        key: 19,
        first_key: 19,
        cases: 4,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("path"), None],
        module: None,
    },
    BuiltinCase {
        name: "NotAllowed",
        ty: "FileError",
        key: 20,
        first_key: 19,
        cases: 4,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("path"), None],
        module: None,
    },
    BuiltinCase {
        name: "NotText",
        ty: "FileError",
        key: 21,
        first_key: 19,
        cases: 4,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("path"), None],
        module: None,
    },
    BuiltinCase {
        name: "Failed",
        ty: "FileError",
        key: 22,
        first_key: 19,
        cases: 4,
        parameters: 0,
        count: 2,
        parameter: 0,
        fields: &[Some("path"), Some("reason")],
        module: None,
    },
    BuiltinCase {
        name: "Entry",
        ty: "Entry",
        key: 23,
        first_key: 23,
        cases: 1,
        parameters: 0,
        count: 2,
        parameter: 0,
        fields: &[Some("name"), Some("kind")],
        module: None,
    },
    BuiltinCase {
        name: "ServiceDown",
        ty: "SimulationError",
        key: 24,
        first_key: 24,
        cases: 2,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "ToolFailed",
        ty: "SimulationError",
        key: 25,
        first_key: 24,
        cases: 2,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: None,
    },
    BuiltinCase {
        name: "UnknownHost",
        ty: "NetworkError",
        key: 26,
        first_key: 26,
        cases: 6,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("host"), None],
        module: Some("Network"),
    },
    BuiltinCase {
        name: "Refused",
        ty: "NetworkError",
        key: 27,
        first_key: 26,
        cases: 6,
        parameters: 0,
        count: 2,
        parameter: 0,
        fields: &[Some("host"), Some("port")],
        module: Some("Network"),
    },
    BuiltinCase {
        name: "TimedOut",
        ty: "NetworkError",
        key: 28,
        first_key: 26,
        cases: 6,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: Some("Network"),
    },
    BuiltinCase {
        name: "Closed",
        ty: "NetworkError",
        key: 29,
        first_key: 26,
        cases: 6,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: Some("Network"),
    },
    BuiltinCase {
        name: "Broken",
        ty: "NetworkError",
        key: 30,
        first_key: 26,
        cases: 6,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("reason"), None],
        module: Some("Network"),
    },
    BuiltinCase {
        name: "Certificate",
        ty: "NetworkError",
        key: 31,
        first_key: 26,
        cases: 6,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("reason"), None],
        module: Some("Network"),
    },
    BuiltinCase {
        name: "OutsideFolder",
        ty: "SqliteError",
        key: 32,
        first_key: 32,
        cases: 3,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("path"), None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "NotPermitted",
        ty: "SqliteError",
        key: 33,
        first_key: 32,
        cases: 3,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("reason"), None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "SqlFailed",
        ty: "SqliteError",
        key: 34,
        first_key: 32,
        cases: 3,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[Some("message"), None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "Null",
        ty: "Sqlite.Value",
        key: 35,
        first_key: 35,
        cases: 5,
        parameters: 0,
        count: 0,
        parameter: 0,
        fields: &[None, None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "Integer",
        ty: "Sqlite.Value",
        key: 36,
        first_key: 35,
        cases: 5,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[None, None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "Real",
        ty: "Sqlite.Value",
        key: 37,
        first_key: 35,
        cases: 5,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[None, None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "String",
        ty: "Sqlite.Value",
        key: 38,
        first_key: 35,
        cases: 5,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[None, None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "Blob",
        ty: "Sqlite.Value",
        key: 39,
        first_key: 35,
        cases: 5,
        parameters: 0,
        count: 1,
        parameter: 0,
        fields: &[None, None],
        module: Some("Sqlite"),
    },
    BuiltinCase {
        name: "Rows",
        ty: "Sqlite.Rows",
        key: 40,
        first_key: 40,
        cases: 1,
        parameters: 0,
        count: 2,
        parameter: 0,
        fields: &[Some("columns"), Some("rows")],
        module: Some("Sqlite"),
    },
    process_case("Process.SendError", "Full", 41, 0, 3, 0, &[None, None]),
    process_case("Process.SendError", "Dead", 41, 1, 3, 0, &[None, None]),
    process_case("Process.SendError", "TooLarge", 41, 2, 3, 0, &[None, None]),
    process_case(
        "Process.ReceiveError",
        "TimedOut",
        44,
        0,
        2,
        0,
        &[None, None],
    ),
    process_case("Process.ReceiveError", "Closed", 44, 1, 2, 0, &[None, None]),
    process_case(
        "Process.SpawnError",
        "TooManyChildren",
        46,
        0,
        4,
        0,
        &[None, None],
    ),
    process_case(
        "Process.SpawnError",
        "TooManyMailboxes",
        46,
        1,
        4,
        0,
        &[None, None],
    ),
    process_case(
        "Process.SpawnError",
        "InvalidOptions",
        46,
        2,
        4,
        0,
        &[None, None],
    ),
    process_case("Process.SpawnError", "Shutdown", 46, 3, 4, 0, &[None, None]),
    process_case(
        "Process.ProcessError",
        "TooManyMonitors",
        50,
        0,
        5,
        0,
        &[None, None],
    ),
    process_case(
        "Process.ProcessError",
        "TooManyLinks",
        50,
        1,
        5,
        0,
        &[None, None],
    ),
    process_case(
        "Process.ProcessError",
        "InvalidTimeout",
        50,
        2,
        5,
        0,
        &[None, None],
    ),
    process_case(
        "Process.ProcessError",
        "NotAlive",
        50,
        3,
        5,
        0,
        &[None, None],
    ),
    process_case(
        "Process.ProcessError",
        "NotOwner",
        50,
        4,
        5,
        0,
        &[None, None],
    ),
    process_case("Process.ExitReason", "Normal", 135, 0, 7, 0, &[None, None]),
    process_case(
        "Process.ExitReason",
        "Stopped",
        135,
        1,
        7,
        1,
        &[Some("reason"), None],
    ),
    process_case(
        "Process.ExitReason",
        "OutOfMemory",
        135,
        2,
        7,
        0,
        &[None, None],
    ),
    process_case(
        "Process.ExitReason",
        "WorkLimit",
        135,
        3,
        7,
        0,
        &[None, None],
    ),
    process_case("Process.ExitReason", "Killed", 135, 4, 7, 0, &[None, None]),
    process_case(
        "Process.ExitReason",
        "SimulatedCrash",
        135,
        5,
        7,
        0,
        &[None, None],
    ),
    process_case(
        "Process.ExitReason",
        "CodePurged",
        135,
        6,
        7,
        0,
        &[None, None],
    ),
    process_case(
        "Process.InboxItem",
        "Message",
        INBOX_ITEM_KEY,
        0,
        4,
        1,
        &[None, None],
    ),
    process_case(
        "Process.InboxItem",
        "Down",
        INBOX_ITEM_KEY,
        1,
        4,
        2,
        &[Some("monitor"), Some("reason")],
    ),
    process_case(
        "Process.InboxItem",
        "Exit",
        INBOX_ITEM_KEY,
        2,
        4,
        2,
        &[Some("from"), Some("reason")],
    ),
    process_case(
        "Process.InboxItem",
        "CodeSwap",
        INBOX_ITEM_KEY,
        3,
        4,
        0,
        &[None, None],
    ),
    process_case("Process.SwapError", "NotOwner", 146, 0, 4, 0, &[None, None]),
    process_case(
        "Process.SwapError",
        "EntryNotFound",
        146,
        1,
        4,
        0,
        &[None, None],
    ),
    process_case(
        "Process.SwapError",
        "SchemaMismatch",
        146,
        2,
        4,
        0,
        &[None, None],
    ),
    process_case(
        "Process.SwapError",
        "UntransferableState",
        146,
        3,
        4,
        0,
        &[None, None],
    ),
    process_case(
        "Process.SpawnOptions",
        "SpawnOptions",
        64,
        0,
        1,
        2,
        &[Some("mailbox_capacity"), Some("max_heap_bytes")],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "BindDenied",
        65,
        0,
        10,
        2,
        &[Some("host"), Some("port")],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "AddressInUse",
        65,
        1,
        10,
        2,
        &[Some("host"), Some("port")],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "InvalidTls",
        65,
        2,
        10,
        1,
        &[Some("reason"), None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "TooManyConnections",
        65,
        3,
        10,
        0,
        &[None, None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "BodyTooLarge",
        65,
        4,
        10,
        1,
        &[Some("limit"), None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "TimedOut",
        65,
        5,
        10,
        0,
        &[None, None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "ProtocolError",
        65,
        6,
        10,
        1,
        &[Some("reason"), None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "AlreadyResponded",
        65,
        7,
        10,
        0,
        &[None, None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "ConnectionClosed",
        65,
        8,
        10,
        0,
        &[None, None],
    ),
    http_server_case(
        "HttpServer.ServerError",
        "IoError",
        65,
        9,
        10,
        1,
        &[Some("reason"), None],
    ),
    http_server_case("HttpServer.WsMessage", "WsText", 75, 0, 3, 1, &[None, None]),
    http_server_case(
        "HttpServer.WsMessage",
        "WsBytes",
        75,
        1,
        3,
        1,
        &[None, None],
    ),
    http_server_case(
        "HttpServer.WsMessage",
        "WsClosed",
        75,
        2,
        3,
        2,
        &[Some("code"), Some("reason")],
    ),
    stdlib_case(
        "Crypto",
        "Crypto.CryptoError",
        "InvalidKeyLength",
        78,
        0,
        6,
        &[Some("expected"), Some("got")],
    ),
    stdlib_case(
        "Crypto",
        "Crypto.CryptoError",
        "InvalidNonceLength",
        78,
        1,
        6,
        &[Some("expected"), Some("got")],
    ),
    stdlib_case(
        "Crypto",
        "Crypto.CryptoError",
        "InvalidSaltLength",
        78,
        2,
        6,
        &[Some("got")],
    ),
    stdlib_case(
        "Crypto",
        "Crypto.CryptoError",
        "DecryptionFailed",
        78,
        3,
        6,
        &[],
    ),
    stdlib_case(
        "Crypto",
        "Crypto.CryptoError",
        "EncodingFailed",
        78,
        4,
        6,
        &[Some("reason")],
    ),
    stdlib_case(
        "Crypto",
        "Crypto.CryptoError",
        "UnsupportedAlgorithm",
        78,
        5,
        6,
        &[Some("alg")],
    ),
    stdlib_case("Crypto", "Crypto.SignatureAlg", "Ed25519", 84, 0, 4, &[]),
    stdlib_case("Crypto", "Crypto.SignatureAlg", "Es256Asn1", 84, 1, 4, &[]),
    stdlib_case("Crypto", "Crypto.SignatureAlg", "Es256Fixed", 84, 2, 4, &[]),
    stdlib_case("Crypto", "Crypto.SignatureAlg", "Rs256", 84, 3, 4, &[]),
    stdlib_case(
        "Compress",
        "Compress.CompressError",
        "InvalidLimit",
        88,
        0,
        3,
        &[Some("limit")],
    ),
    stdlib_case(
        "Compress",
        "Compress.CompressError",
        "OutputLimit",
        88,
        1,
        3,
        &[Some("limit")],
    ),
    stdlib_case(
        "Compress",
        "Compress.CompressError",
        "InvalidData",
        88,
        2,
        3,
        &[Some("reason")],
    ),
    stdlib_case(
        "Regex",
        "Regex.RegexError",
        "InvalidPattern",
        91,
        0,
        3,
        &[Some("reason")],
    ),
    stdlib_case(
        "Regex",
        "Regex.RegexError",
        "PatternTooLarge",
        91,
        1,
        3,
        &[Some("limit")],
    ),
    stdlib_case(
        "Regex",
        "Regex.RegexError",
        "OutputTooLarge",
        91,
        2,
        3,
        &[Some("limit")],
    ),
    stdlib_case(
        "Regex",
        "Regex.Match",
        "Match",
        94,
        0,
        1,
        &[Some("start"), Some("end_at"), Some("text")],
    ),
    stdlib_case("Json", "Json.JsonProblem", "UnexpectedEnd", 95, 0, 6, &[]),
    stdlib_case(
        "Json",
        "Json.JsonProblem",
        "Unexpected",
        95,
        1,
        6,
        &[Some("found")],
    ),
    stdlib_case("Json", "Json.JsonProblem", "BadNumber", 95, 2, 6, &[]),
    stdlib_case("Json", "Json.JsonProblem", "BadEscape", 95, 3, 6, &[]),
    stdlib_case(
        "Json",
        "Json.JsonProblem",
        "DuplicateKey",
        95,
        4,
        6,
        &[Some("key")],
    ),
    stdlib_case("Json", "Json.JsonProblem", "TooDeep", 95, 5, 6, &[]),
    stdlib_case(
        "Json",
        "Json.JsonError",
        "JsonError",
        101,
        0,
        1,
        &[Some("line"), Some("column"), Some("problem")],
    ),
    stdlib_case("Json", "Json.Token", "TokenNull", 102, 0, 6, &[]),
    stdlib_case("Json", "Json.Token", "TokenBool", 102, 1, 6, &[None]),
    stdlib_case("Json", "Json.Token", "TokenNumber", 102, 2, 6, &[None]),
    stdlib_case("Json", "Json.Token", "TokenString", 102, 3, 6, &[None]),
    stdlib_case("Json", "Json.Token", "TokenArray", 102, 4, 6, &[None]),
    stdlib_case("Json", "Json.Token", "TokenObject", 102, 5, 6, &[None]),
    stdlib_case(
        "Tz",
        "Tz.ZonedTime",
        "ZonedTime",
        108,
        0,
        1,
        &[
            Some("utc"),
            Some("civil"),
            Some("offset_seconds"),
            Some("daylight?"),
            Some("abbreviation"),
        ],
    ),
    stdlib_case("Tz", "Tz.LocalResolution", "Unique", 109, 0, 3, &[None]),
    stdlib_case(
        "Tz",
        "Tz.LocalResolution",
        "Ambiguous",
        109,
        1,
        3,
        &[Some("earlier"), Some("later")],
    ),
    stdlib_case(
        "Tz",
        "Tz.LocalResolution",
        "Skipped",
        109,
        2,
        3,
        &[Some("before"), Some("after")],
    ),
    stdlib_case(
        "Command",
        "Command.CommandError",
        "OutsideFolder",
        112,
        0,
        5,
        &[Some("path")],
    ),
    stdlib_case(
        "Command",
        "Command.CommandError",
        "NotPermitted",
        112,
        1,
        5,
        &[Some("program")],
    ),
    stdlib_case(
        "Command",
        "Command.CommandError",
        "TimedOut",
        112,
        2,
        5,
        &[],
    ),
    stdlib_case(
        "Command",
        "Command.CommandError",
        "OutputTooLarge",
        112,
        3,
        5,
        &[],
    ),
    stdlib_case(
        "Command",
        "Command.CommandError",
        "SpawnFailed",
        112,
        4,
        5,
        &[Some("reason")],
    ),
    stdlib_case(
        "Command",
        "Command.Output",
        "Output",
        117,
        0,
        1,
        &[Some("status"), Some("stdout"), Some("stderr")],
    ),
    stdlib_case(
        "Command",
        "Command.Chunk",
        "Chunk",
        118,
        0,
        1,
        &[Some("stdout"), Some("stderr"), Some("eof"), Some("status")],
    ),
    stdlib_case(
        "Sqlite",
        "Sqlite.ExecResult",
        "ExecResult",
        119,
        0,
        1,
        &[Some("changes"), Some("last_insert_rowid")],
    ),
    stdlib_case(
        "Sqlite",
        "Sqlite.QueryStats",
        "QueryStats",
        120,
        0,
        1,
        &[Some("query_count"), Some("exec_count"), Some("statements")],
    ),
    stdlib_case(
        "Files",
        "Files.FileStat",
        "FileStat",
        121,
        0,
        1,
        &[Some("kind"), Some("size"), Some("mtime")],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsKey",
        "WsKey",
        122,
        0,
        1,
        &[Some("key"), Some("accept")],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsError",
        "WsInvalidFrame",
        123,
        0,
        1,
        &[],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsFrame",
        "WsText",
        124,
        0,
        6,
        &[None],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsFrame",
        "WsBinary",
        124,
        1,
        6,
        &[None],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsFrame",
        "WsPing",
        124,
        2,
        6,
        &[None],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsFrame",
        "WsPong",
        124,
        3,
        6,
        &[None],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsFrame",
        "WsClose",
        124,
        4,
        6,
        &[None],
    ),
    stdlib_case(
        "Connection",
        "Connection.WsFrame",
        "WsProtocolError",
        124,
        5,
        6,
        &[None],
    ),
    stdlib_case(
        "Network",
        "Network.ScriptedReply",
        "ReplyBytes",
        130,
        0,
        3,
        &[Some("bytes")],
    ),
    stdlib_case(
        "Network",
        "Network.ScriptedReply",
        "ReplyFail",
        130,
        1,
        3,
        &[Some("error")],
    ),
    stdlib_case(
        "Network",
        "Network.ScriptedReply",
        "ReplyTruncateAfter",
        130,
        2,
        3,
        &[Some("bytes")],
    ),
    stdlib_case(
        "Network",
        "Network.ScriptedExchange",
        "ScriptedExchange",
        133,
        0,
        1,
        &[Some("method"), Some("url"), Some("replies")],
    ),
    stdlib_case(
        "Network",
        "Network.RecordedCall",
        "RecordedCall",
        134,
        0,
        1,
        &[Some("method"), Some("url"), Some("headers"), Some("body")],
    ),
];

#[must_use]
pub fn builtin_case_by_name(name: &[u8], prefix: Option<&[u8]>) -> Option<&'static BuiltinCase> {
    BUILTIN_CASES.iter().find(|case| {
        case.name.as_bytes() == name
            && match (prefix, case.module) {
                (None, None) => true,
                (Some(p), Some(m)) => p == m.as_bytes(),
                (None, Some(_)) | (Some(_), None) => false,
            }
    })
}

#[must_use]
pub fn builtin_case_by_name_for_type(
    name: &[u8],
    prefix: Option<&[u8]>,
    expected_ty: Option<&str>,
) -> Option<&'static BuiltinCase> {
    if let Some(ty) = expected_ty
        && let Some(found) = BUILTIN_CASES.iter().find(|case| {
            case.ty == ty
                && case.name.as_bytes() == name
                && match (prefix, case.module) {
                    (None, None) => true,
                    (Some(p), Some(m)) => p == m.as_bytes(),
                    (None, Some(_)) | (Some(_), None) => false,
                }
        })
    {
        return Some(found);
    }
    builtin_case_by_name(name, prefix)
}

#[must_use]
pub fn builtin_case_by_key(key: u32) -> Option<&'static BuiltinCase> {
    BUILTIN_CASES.iter().find(|case| case.key == key)
}

#[must_use]
pub fn builtin_case_by_type(ty: &str) -> Option<&'static BuiltinCase> {
    BUILTIN_CASES.iter().find(|case| case.ty == ty)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceTypeKind {
    Named,
    Parameter,
    Function,
    Tuple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TypeOwner {
    None,
    Source(SymRef),
    Native(NativeSigId),
    BuiltinOption,
    BuiltinResult,
}

impl TypeOwner {
    #[must_use]
    pub const fn as_source(self) -> Option<SymRef> {
        match self {
            Self::Source(sym) => Some(sym),
            Self::None | Self::Native(_) | Self::BuiltinOption | Self::BuiltinResult => None,
        }
    }

    #[must_use]
    pub const fn as_native(self) -> Option<NativeSigId> {
        match self {
            Self::Native(id) => Some(id),
            Self::None | Self::Source(_) | Self::BuiltinOption | Self::BuiltinResult => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceType {
    pub kind: SourceTypeKind,
    pub name: String,
    pub module: Option<ModuleId>,
    pub owner: TypeOwner,
    pub arguments: Vec<TypeId>,
    pub height: u32,
    pub param_index: Option<u8>,
    pub parameters: u32,
}

impl SourceType {
    #[must_use]
    pub fn is_builtin_named(&self, target: &str) -> bool {
        self.kind == SourceTypeKind::Named && self.module.is_none() && self.name == target
    }

    #[must_use]
    pub fn param_slot(&self) -> Option<usize> {
        if self.kind != SourceTypeKind::Parameter {
            return None;
        }
        self.param_index
            .filter(|&slot| u64::from(slot) < MO_LIMIT_TYPE_PARAMETERS)
            .map(usize::from)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct InternKey {
    kind: SourceTypeKind,
    module: Option<ModuleId>,
    owner: TypeOwner,
    name: String,
    param_index: Option<u8>,
    arguments: Vec<TypeId>,
}

#[derive(Debug, Clone, Default)]
pub struct TypeArena {
    types: Vec<SourceType>,
    index: HashMap<InternKey, TypeId>,
}

impl TypeArena {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.types.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }

    #[must_use]
    pub fn get(&self, id: TypeId) -> &SourceType {
        &self.types[id.index()]
    }

    pub fn intern(
        &mut self,
        kind: SourceTypeKind,
        name: impl Into<String>,
        module: Option<ModuleId>,
        owner: TypeOwner,
        arguments: Vec<TypeId>,
    ) -> TypeId {
        self.intern_with_slot(kind, name, module, owner, None, arguments)
    }

    pub fn intern_param(
        &mut self,
        name: impl Into<String>,
        module: Option<ModuleId>,
        owner: TypeOwner,
        slot: u8,
    ) -> TypeId {
        self.intern_with_slot(
            SourceTypeKind::Parameter,
            name,
            module,
            owner,
            Some(slot),
            Vec::new(),
        )
    }

    fn intern_with_slot(
        &mut self,
        kind: SourceTypeKind,
        name: impl Into<String>,
        module: Option<ModuleId>,
        owner: TypeOwner,
        param_index: Option<u8>,
        arguments: Vec<TypeId>,
    ) -> TypeId {
        let name = name.into();
        let param_index = if kind == SourceTypeKind::Parameter {
            param_index
        } else {
            None
        };
        let key = InternKey {
            kind,
            module,
            owner,
            name: name.clone(),
            param_index,
            arguments: arguments.clone(),
        };
        if let Some(&existing) = self.index.get(&key) {
            return existing;
        }
        let mut height = 0u32;
        let mut parameters = if kind == SourceTypeKind::Parameter {
            param_index
                .filter(|&slot| u64::from(slot) < MO_LIMIT_TYPE_PARAMETERS)
                .map_or(0, |slot| 1u32 << u32::from(slot))
        } else {
            0
        };
        for &arg in &arguments {
            let child = &self.types[arg.index()];
            let path = child.height.saturating_add(1);
            if path > height {
                height = path;
            }
            parameters |= child.parameters;
        }
        let id = TypeId(self.types.len() as u32);
        self.types.push(SourceType {
            kind,
            name,
            module,
            owner,
            arguments,
            height,
            param_index,
            parameters,
        });
        self.index.insert(key, id);
        id
    }

    pub fn alloc_override(&mut self, ty: SourceType) -> TypeId {
        let id = TypeId(self.types.len() as u32);
        self.types.push(ty);
        id
    }

    pub fn intern_builtin(&mut self, name: &str) -> TypeId {
        self.intern(
            SourceTypeKind::Named,
            name,
            None,
            TypeOwner::None,
            Vec::new(),
        )
    }

    pub fn intern_builtin_applied(&mut self, name: &str, arguments: Vec<TypeId>) -> TypeId {
        self.intern(
            SourceTypeKind::Named,
            name,
            None,
            TypeOwner::None,
            arguments,
        )
    }

    pub fn intern_option_template(&mut self) -> TypeId {
        let param_t = self.intern_param("T", None, TypeOwner::BuiltinOption, 0);
        self.intern_builtin_applied("Option", vec![param_t])
    }

    pub fn intern_result_template(&mut self) -> TypeId {
        let param_t = self.intern_param("T", None, TypeOwner::BuiltinResult, 0);
        let param_e = self.intern_param("E", None, TypeOwner::BuiltinResult, 1);
        self.intern_builtin_applied("Result", vec![param_t, param_e])
    }

    #[must_use]
    pub fn structurally_equal(&self, a: TypeId, b: TypeId) -> bool {
        if a == b {
            return true;
        }
        let ta = self.get(a);
        let tb = self.get(b);
        if ta.kind != tb.kind
            || ta.module != tb.module
            || ta.owner != tb.owner
            || ta.name != tb.name
            || ta.param_index != tb.param_index
            || ta.arguments.len() != tb.arguments.len()
        {
            return false;
        }
        ta.arguments
            .iter()
            .zip(tb.arguments.iter())
            .all(|(&x, &y)| self.structurally_equal(x, y))
    }
}
