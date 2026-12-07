#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StdlibTypeId {
    CryptoError,
    SignatureAlg,
    CompressError,
    RegexError,
    RegexMatch,
    JsonProblem,
    JsonError,
    JsonToken,
    TzZonedTime,
    TzLocalResolution,
    CommandError,
    CommandOutput,
    CommandChunk,
    SqliteExecResult,
    SqliteQueryStats,
    FilesFileStat,
    ConnectionWsKey,
    ConnectionWsError,
    ConnectionWsFrame,
    NetworkScriptedReply,
    NetworkScriptedExchange,
    NetworkRecordedCall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdlibFieldType {
    Bool,
    Int,
    Char,
    Text,
    Bytes,
    Time,
    NetworkError,
    OptionInt,
    ListText,
    ListTextPair,
    Stdlib(StdlibTypeId),
    ListStdlib(StdlibTypeId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdlibFieldSpec {
    pub name: Option<&'static str>,
    pub ty: StdlibFieldType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdlibCaseSpec {
    pub name: &'static str,
    pub fields: &'static [StdlibFieldSpec],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdlibTypeSpec {
    pub id: StdlibTypeId,
    pub module: &'static str,
    pub short_name: &'static str,
    pub full_name: &'static str,
    pub wire_name: &'static str,
    pub is_struct: bool,
    pub cases: &'static [StdlibCaseSpec],
}

const fn named(name: &'static str, ty: StdlibFieldType) -> StdlibFieldSpec {
    StdlibFieldSpec {
        name: Some(name),
        ty,
    }
}

const fn pos(ty: StdlibFieldType) -> StdlibFieldSpec {
    StdlibFieldSpec { name: None, ty }
}

pub const STDLIB_TYPES: &[StdlibTypeSpec] = &[
    StdlibTypeSpec {
        id: StdlibTypeId::CryptoError,
        module: "Crypto",
        short_name: "CryptoError",
        full_name: "Crypto.CryptoError",
        wire_name: "cryptoError",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "InvalidKeyLength",
                fields: &[
                    named("expected", StdlibFieldType::Int),
                    named("got", StdlibFieldType::Int),
                ],
            },
            StdlibCaseSpec {
                name: "InvalidNonceLength",
                fields: &[
                    named("expected", StdlibFieldType::Int),
                    named("got", StdlibFieldType::Int),
                ],
            },
            StdlibCaseSpec {
                name: "InvalidSaltLength",
                fields: &[named("got", StdlibFieldType::Int)],
            },
            StdlibCaseSpec {
                name: "DecryptionFailed",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "EncodingFailed",
                fields: &[named("reason", StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "UnsupportedAlgorithm",
                fields: &[named("alg", StdlibFieldType::Text)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::SignatureAlg,
        module: "Crypto",
        short_name: "SignatureAlg",
        full_name: "Crypto.SignatureAlg",
        wire_name: "signatureAlg",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "Ed25519",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "Es256Asn1",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "Es256Fixed",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "Rs256",
                fields: &[],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::CompressError,
        module: "Compress",
        short_name: "CompressError",
        full_name: "Compress.CompressError",
        wire_name: "compressError",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "InvalidLimit",
                fields: &[named("limit", StdlibFieldType::Int)],
            },
            StdlibCaseSpec {
                name: "OutputLimit",
                fields: &[named("limit", StdlibFieldType::Int)],
            },
            StdlibCaseSpec {
                name: "InvalidData",
                fields: &[named("reason", StdlibFieldType::Text)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::RegexError,
        module: "Regex",
        short_name: "RegexError",
        full_name: "Regex.RegexError",
        wire_name: "regexError",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "InvalidPattern",
                fields: &[named("reason", StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "PatternTooLarge",
                fields: &[named("limit", StdlibFieldType::Int)],
            },
            StdlibCaseSpec {
                name: "OutputTooLarge",
                fields: &[named("limit", StdlibFieldType::Int)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::RegexMatch,
        module: "Regex",
        short_name: "Match",
        full_name: "Regex.Match",
        wire_name: "regexMatch",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "Match",
            fields: &[
                named("start", StdlibFieldType::Int),
                named("end_at", StdlibFieldType::Int),
                named("text", StdlibFieldType::Text),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::JsonProblem,
        module: "Json",
        short_name: "JsonProblem",
        full_name: "Json.JsonProblem",
        wire_name: "jsonProblem",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "UnexpectedEnd",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "Unexpected",
                fields: &[named("found", StdlibFieldType::Char)],
            },
            StdlibCaseSpec {
                name: "BadNumber",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "BadEscape",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "DuplicateKey",
                fields: &[named("key", StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "TooDeep",
                fields: &[],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::JsonError,
        module: "Json",
        short_name: "JsonError",
        full_name: "Json.JsonError",
        wire_name: "jsonError",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "JsonError",
            fields: &[
                named("line", StdlibFieldType::Int),
                named("column", StdlibFieldType::Int),
                named(
                    "problem",
                    StdlibFieldType::Stdlib(StdlibTypeId::JsonProblem),
                ),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::JsonToken,
        module: "Json",
        short_name: "Token",
        full_name: "Json.Token",
        wire_name: "jsonToken",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "TokenNull",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "TokenBool",
                fields: &[pos(StdlibFieldType::Bool)],
            },
            StdlibCaseSpec {
                name: "TokenNumber",
                fields: &[pos(StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "TokenString",
                fields: &[pos(StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "TokenArray",
                fields: &[pos(StdlibFieldType::Int)],
            },
            StdlibCaseSpec {
                name: "TokenObject",
                fields: &[pos(StdlibFieldType::Int)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::TzZonedTime,
        module: "Tz",
        short_name: "ZonedTime",
        full_name: "Tz.ZonedTime",
        wire_name: "tzZonedTime",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "ZonedTime",
            fields: &[
                named("utc", StdlibFieldType::Time),
                named("civil", StdlibFieldType::Time),
                named("offset_seconds", StdlibFieldType::Int),
                named("daylight?", StdlibFieldType::Bool),
                named("abbreviation", StdlibFieldType::Text),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::TzLocalResolution,
        module: "Tz",
        short_name: "LocalResolution",
        full_name: "Tz.LocalResolution",
        wire_name: "tzLocalResolution",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "Unique",
                fields: &[pos(StdlibFieldType::Time)],
            },
            StdlibCaseSpec {
                name: "Ambiguous",
                fields: &[
                    named("earlier", StdlibFieldType::Time),
                    named("later", StdlibFieldType::Time),
                ],
            },
            StdlibCaseSpec {
                name: "Skipped",
                fields: &[
                    named("before", StdlibFieldType::Time),
                    named("after", StdlibFieldType::Time),
                ],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::CommandError,
        module: "Command",
        short_name: "CommandError",
        full_name: "Command.CommandError",
        wire_name: "commandError",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "OutsideFolder",
                fields: &[named("path", StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "NotPermitted",
                fields: &[named("program", StdlibFieldType::Text)],
            },
            StdlibCaseSpec {
                name: "TimedOut",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "OutputTooLarge",
                fields: &[],
            },
            StdlibCaseSpec {
                name: "SpawnFailed",
                fields: &[named("reason", StdlibFieldType::Text)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::CommandOutput,
        module: "Command",
        short_name: "Output",
        full_name: "Command.Output",
        wire_name: "commandOutput",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "Output",
            fields: &[
                named("status", StdlibFieldType::Int),
                named("stdout", StdlibFieldType::Text),
                named("stderr", StdlibFieldType::Text),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::CommandChunk,
        module: "Command",
        short_name: "Chunk",
        full_name: "Command.Chunk",
        wire_name: "commandChunk",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "Chunk",
            fields: &[
                named("stdout", StdlibFieldType::Bytes),
                named("stderr", StdlibFieldType::Bytes),
                named("eof", StdlibFieldType::Bool),
                named("status", StdlibFieldType::OptionInt),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::SqliteExecResult,
        module: "Sqlite",
        short_name: "ExecResult",
        full_name: "Sqlite.ExecResult",
        wire_name: "sqliteExecResult",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "ExecResult",
            fields: &[
                named("changes", StdlibFieldType::Int),
                named("last_insert_rowid", StdlibFieldType::Int),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::SqliteQueryStats,
        module: "Sqlite",
        short_name: "QueryStats",
        full_name: "Sqlite.QueryStats",
        wire_name: "sqliteQueryStats",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "QueryStats",
            fields: &[
                named("query_count", StdlibFieldType::Int),
                named("exec_count", StdlibFieldType::Int),
                named("statements", StdlibFieldType::ListText),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::FilesFileStat,
        module: "Files",
        short_name: "FileStat",
        full_name: "Files.FileStat",
        wire_name: "filesFileStat",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "FileStat",
            fields: &[
                named("kind", StdlibFieldType::Text),
                named("size", StdlibFieldType::Int),
                named("mtime", StdlibFieldType::Time),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::ConnectionWsKey,
        module: "Connection",
        short_name: "WsKey",
        full_name: "Connection.WsKey",
        wire_name: "wsKey",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "WsKey",
            fields: &[
                named("key", StdlibFieldType::Text),
                named("accept", StdlibFieldType::Text),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::ConnectionWsError,
        module: "Connection",
        short_name: "WsError",
        full_name: "Connection.WsError",
        wire_name: "wsError",
        is_struct: false,
        cases: &[StdlibCaseSpec {
            name: "WsInvalidFrame",
            fields: &[],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::ConnectionWsFrame,
        module: "Connection",
        short_name: "WsFrame",
        full_name: "Connection.WsFrame",
        wire_name: "wsFrame",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "WsText",
                fields: &[pos(StdlibFieldType::Bytes)],
            },
            StdlibCaseSpec {
                name: "WsBinary",
                fields: &[pos(StdlibFieldType::Bytes)],
            },
            StdlibCaseSpec {
                name: "WsPing",
                fields: &[pos(StdlibFieldType::Bytes)],
            },
            StdlibCaseSpec {
                name: "WsPong",
                fields: &[pos(StdlibFieldType::Bytes)],
            },
            StdlibCaseSpec {
                name: "WsClose",
                fields: &[pos(StdlibFieldType::Bytes)],
            },
            StdlibCaseSpec {
                name: "WsProtocolError",
                fields: &[pos(StdlibFieldType::Bytes)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::NetworkScriptedReply,
        module: "Network",
        short_name: "ScriptedReply",
        full_name: "Network.ScriptedReply",
        wire_name: "networkScriptedReply",
        is_struct: false,
        cases: &[
            StdlibCaseSpec {
                name: "ReplyBytes",
                fields: &[named("bytes", StdlibFieldType::Bytes)],
            },
            StdlibCaseSpec {
                name: "ReplyFail",
                fields: &[named("error", StdlibFieldType::NetworkError)],
            },
            StdlibCaseSpec {
                name: "ReplyTruncateAfter",
                fields: &[named("bytes", StdlibFieldType::Int)],
            },
        ],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::NetworkScriptedExchange,
        module: "Network",
        short_name: "ScriptedExchange",
        full_name: "Network.ScriptedExchange",
        wire_name: "networkScriptedExchange",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "ScriptedExchange",
            fields: &[
                named("method", StdlibFieldType::Text),
                named("url", StdlibFieldType::Text),
                named(
                    "replies",
                    StdlibFieldType::ListStdlib(StdlibTypeId::NetworkScriptedReply),
                ),
            ],
        }],
    },
    StdlibTypeSpec {
        id: StdlibTypeId::NetworkRecordedCall,
        module: "Network",
        short_name: "RecordedCall",
        full_name: "Network.RecordedCall",
        wire_name: "networkRecordedCall",
        is_struct: true,
        cases: &[StdlibCaseSpec {
            name: "RecordedCall",
            fields: &[
                named("method", StdlibFieldType::Text),
                named("url", StdlibFieldType::Text),
                named("headers", StdlibFieldType::ListTextPair),
                named("body", StdlibFieldType::Bytes),
            ],
        }],
    },
];

impl StdlibTypeId {
    #[must_use]
    pub const fn spec(self) -> &'static StdlibTypeSpec {
        &STDLIB_TYPES[self as usize]
    }

    #[must_use]
    pub fn by_full_name(name: &str) -> Option<&'static StdlibTypeSpec> {
        STDLIB_TYPES.iter().find(|s| s.full_name == name)
    }

    #[must_use]
    pub fn by_module_and_short(module: &[u8], short: &[u8]) -> Option<&'static StdlibTypeSpec> {
        STDLIB_TYPES
            .iter()
            .find(|s| s.module.as_bytes() == module && s.short_name.as_bytes() == short)
    }

    #[must_use]
    pub fn by_wire_name(wire: &str) -> Option<&'static StdlibTypeSpec> {
        STDLIB_TYPES.iter().find(|s| s.wire_name == wire)
    }

    #[must_use]
    pub fn by_struct_field(qualified: &str) -> Option<(&'static StdlibTypeSpec, usize)> {
        let (ty_part, field_part) = qualified.rsplit_once('.')?;
        let spec = Self::by_full_name(ty_part)?;
        if !spec.is_struct {
            return None;
        }
        let pos = spec.cases[0]
            .fields
            .iter()
            .position(|f| f.name == Some(field_part))?;
        Some((spec, pos))
    }
}
