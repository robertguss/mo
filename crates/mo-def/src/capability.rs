#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u32)]
pub enum Capability {
    Args = 0,
    Env = 1,
    Console = 2,
    Files = 3,
    ReadFiles = 4,
    Clock = 5,
    Random = 6,
    Simulation = 7,
    Network = 8,
    Connection = 9,
    Sqlite = 10,
    Database = 11,
    Command = 12,
    SecureRandom = 13,
    File = 14,
    Process = 15,
    Processes = 18,
    Pid = 19,
    Mailbox = 20,
    MonitorRef = 21,
    ProcessId = 22,
    HttpServer = 23,
    HttpListener = 24,
    HttpExchange = 25,
    HttpBodyReader = 26,
    HttpBodyWriter = 27,
    HttpSseStream = 28,
    HttpWebSocket = 29,
}

impl Capability {
    pub const COUNT: usize = 28;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Args,
        Self::Env,
        Self::Console,
        Self::Files,
        Self::ReadFiles,
        Self::Clock,
        Self::Random,
        Self::Simulation,
        Self::Network,
        Self::Connection,
        Self::Sqlite,
        Self::Database,
        Self::Command,
        Self::SecureRandom,
        Self::File,
        Self::Process,
        Self::Processes,
        Self::Pid,
        Self::Mailbox,
        Self::MonitorRef,
        Self::ProcessId,
        Self::HttpServer,
        Self::HttpListener,
        Self::HttpExchange,
        Self::HttpBodyReader,
        Self::HttpBodyWriter,
        Self::HttpSseStream,
        Self::HttpWebSocket,
    ];

    pub const CORE_CAPS: [Self; 25] = [
        Self::Console,
        Self::Files,
        Self::ReadFiles,
        Self::Clock,
        Self::Random,
        Self::Args,
        Self::Env,
        Self::Network,
        Self::Connection,
        Self::Sqlite,
        Self::Database,
        Self::Command,
        Self::SecureRandom,
        Self::File,
        Self::Process,
        Self::Processes,
        Self::MonitorRef,
        Self::ProcessId,
        Self::HttpServer,
        Self::HttpListener,
        Self::HttpExchange,
        Self::HttpBodyReader,
        Self::HttpBodyWriter,
        Self::HttpSseStream,
        Self::HttpWebSocket,
    ];

    pub const USER_NAMES: [&'static str; 27] = {
        let mut out = [""; 27];
        let mut i = 0;
        let mut j = 0;
        while i < Self::ALL.len() {
            let cap = Self::ALL[i];
            if cap.is_user_capability() {
                out[j] = cap.name();
                j += 1;
            }
            i += 1;
        }
        out
    };

    pub const KNOWN_MASK: u64 = {
        let mut mask = 0u64;
        let mut i = 0;
        while i < Self::ALL.len() {
            mask |= Self::ALL[i].mask_bit();
            i += 1;
        }
        mask
    };

    #[must_use]
    pub const fn mask_bit(self) -> u64 {
        1u64 << (self as u32)
    }

    #[must_use]
    pub const fn is_core_cap(self) -> bool {
        !matches!(self, Self::Simulation | Self::Pid | Self::Mailbox)
    }

    #[must_use]
    pub const fn is_user_capability(self) -> bool {
        !matches!(self, Self::Simulation)
    }

    #[must_use]
    pub const fn opener_name(self) -> &'static str {
        match self {
            Self::Connection => "Network",
            Self::Pid | Self::Mailbox | Self::MonitorRef | Self::ProcessId => "Processes",
            Self::ReadFiles | Self::File => "Files",
            Self::Database => "Sqlite",
            Self::Process => "Command",
            Self::HttpListener
            | Self::HttpExchange
            | Self::HttpBodyReader
            | Self::HttpBodyWriter
            | Self::HttpSseStream
            | Self::HttpWebSocket => "HttpServer",
            _ => self.name(),
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cap| cap.name() == name)
    }

    #[must_use]
    pub fn allow_list_to_mask<S: AsRef<str>>(allow: &[S]) -> u64 {
        let mut mask = 0u64;
        for cap in Self::ALL {
            let cap_name = cap.name();
            let opener = cap.opener_name();
            if allow.iter().any(|entry| {
                let name = entry.as_ref();
                name == cap_name || name == opener || (cap == Self::File && name == "ReadFiles")
            }) {
                mask |= cap.mask_bit();
            }
        }
        mask
    }

    #[must_use]
    pub const fn has_message(self) -> bool {
        matches!(self, Self::Pid | Self::Mailbox)
    }

    #[must_use]
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Args),
            1 => Some(Self::Env),
            2 => Some(Self::Console),
            3 => Some(Self::Files),
            4 => Some(Self::ReadFiles),
            5 => Some(Self::Clock),
            6 => Some(Self::Random),
            7 => Some(Self::Simulation),
            8 => Some(Self::Network),
            9 => Some(Self::Connection),
            10 => Some(Self::Sqlite),
            11 => Some(Self::Database),
            12 => Some(Self::Command),
            13 => Some(Self::SecureRandom),
            14 => Some(Self::File),
            15 => Some(Self::Process),
            18 => Some(Self::Processes),
            19 => Some(Self::Pid),
            20 => Some(Self::Mailbox),
            21 => Some(Self::MonitorRef),
            22 => Some(Self::ProcessId),
            23 => Some(Self::HttpServer),
            24 => Some(Self::HttpListener),
            25 => Some(Self::HttpExchange),
            26 => Some(Self::HttpBodyReader),
            27 => Some(Self::HttpBodyWriter),
            28 => Some(Self::HttpSseStream),
            29 => Some(Self::HttpWebSocket),
            _ => None,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Args => "Args",
            Self::Env => "Env",
            Self::Console => "Console",
            Self::Files => "Files",
            Self::ReadFiles => "ReadFiles",
            Self::Clock => "Clock",
            Self::Random => "Random",
            Self::Simulation => "Simulation",
            Self::Network => "Network",
            Self::Connection => "Connection",
            Self::Sqlite => "Sqlite",
            Self::Database => "Sqlite.Database",
            Self::Command => "Command",
            Self::SecureRandom => "SecureRandom",
            Self::File => "Files.File",
            Self::Process => "Command.Process",
            Self::Processes => "Processes",
            Self::Pid => "Pid",
            Self::Mailbox => "Mailbox",
            Self::MonitorRef => "MonitorRef",
            Self::ProcessId => "ProcessId",
            Self::HttpServer => "HttpServer",
            Self::HttpListener => "HttpServer.Listener",
            Self::HttpExchange => "HttpServer.Exchange",
            Self::HttpBodyReader => "HttpServer.BodyReader",
            Self::HttpBodyWriter => "HttpServer.BodyWriter",
            Self::HttpSseStream => "HttpServer.SseStream",
            Self::HttpWebSocket => "HttpServer.WebSocket",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        self.name()
    }

    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Console => "console",
            Self::Files => "files",
            Self::ReadFiles => "readFiles",
            Self::Clock => "clock",
            Self::Random => "random",
            Self::Args => "args",
            Self::Env => "env",
            Self::Simulation => "simulation",
            Self::Network => "network",
            Self::Connection => "connection",
            Self::Sqlite => "sqlite",
            Self::Database => "database",
            Self::Command => "command",
            Self::SecureRandom => "secureRandom",
            Self::File => "file",
            Self::Process => "process",
            Self::Processes => "processes",
            Self::Pid => "pid",
            Self::Mailbox => "mailbox",
            Self::MonitorRef => "monitorRef",
            Self::ProcessId => "processId",
            Self::HttpServer => "httpServer",
            Self::HttpListener => "httpListener",
            Self::HttpExchange => "httpExchange",
            Self::HttpBodyReader => "httpBodyReader",
            Self::HttpBodyWriter => "httpBodyWriter",
            Self::HttpSseStream => "httpSseStream",
            Self::HttpWebSocket => "httpWebSocket",
        }
    }

    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "console" => Some(Self::Console),
            "files" => Some(Self::Files),
            "readFiles" => Some(Self::ReadFiles),
            "clock" => Some(Self::Clock),
            "random" => Some(Self::Random),
            "args" => Some(Self::Args),
            "env" => Some(Self::Env),
            "network" => Some(Self::Network),
            "connection" => Some(Self::Connection),
            "sqlite" => Some(Self::Sqlite),
            "database" => Some(Self::Database),
            "command" => Some(Self::Command),
            "secureRandom" => Some(Self::SecureRandom),
            "file" => Some(Self::File),
            "process" => Some(Self::Process),
            "processes" => Some(Self::Processes),
            "monitorRef" => Some(Self::MonitorRef),
            "processId" => Some(Self::ProcessId),
            "httpServer" => Some(Self::HttpServer),
            "httpListener" => Some(Self::HttpListener),
            "httpExchange" => Some(Self::HttpExchange),
            "httpBodyReader" => Some(Self::HttpBodyReader),
            "httpBodyWriter" => Some(Self::HttpBodyWriter),
            "httpSseStream" => Some(Self::HttpSseStream),
            "httpWebSocket" => Some(Self::HttpWebSocket),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Capability;

    #[test]
    fn capability_tables_round_trip_and_preserve_invariants() {
        for cap in Capability::ALL {
            assert_eq!(Capability::from_u32(cap as u32), Some(cap));
            assert_eq!(Capability::from_name(cap.name()), Some(cap));
            assert!(!cap.display_name().is_empty());
            assert!(!cap.wire_name().is_empty());
            if cap.is_core_cap() {
                assert_eq!(Capability::from_wire(cap.wire_name()), Some(cap));
            } else {
                assert_eq!(Capability::from_wire(cap.wire_name()), None);
            }
            assert!(!cap.opener_name().is_empty());
            assert_eq!(
                cap.has_message(),
                matches!(cap, Capability::Pid | Capability::Mailbox)
            );
            assert_eq!(cap.mask_bit().count_ones(), 1);
            assert_eq!(
                cap.is_user_capability(),
                Capability::USER_NAMES.contains(&cap.name())
            );
        }
        assert_eq!(Capability::from_u32(16), None);
        assert_eq!(Capability::from_u32(17), None);
        assert_eq!(Capability::from_u32(30), None);
        assert_eq!(Capability::from_wire("unknown"), None);
        assert_eq!(Capability::from_name("NotACap"), None);
        for name in Capability::USER_NAMES {
            assert_ne!(Capability::allow_list_to_mask(&[name]), 0);
        }
        assert_eq!(Capability::allow_list_to_mask(&["NotACap"]), 0);
        assert_eq!(
            Capability::allow_list_to_mask(&["ReadFiles", "Clock"]),
            Capability::ReadFiles.mask_bit()
                | Capability::File.mask_bit()
                | Capability::Clock.mask_bit()
        );
        assert_eq!(Capability::CORE_CAPS.len(), 25);
        for cap in Capability::CORE_CAPS {
            assert!(cap.is_core_cap());
        }
    }
}
