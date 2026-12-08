#![forbid(unsafe_code)]

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Engine {
    #[default]
    Vm,
    Jit,
}

impl Engine {
    #[must_use]
    pub const fn default_production() -> Self {
        if jit_available() { Self::Jit } else { Self::Vm }
    }

    #[must_use]
    pub const fn is_available(self) -> bool {
        match self {
            Self::Vm => true,
            Self::Jit => jit_available(),
        }
    }
}

#[cfg(feature = "jit")]
const fn jit_available() -> bool {
    mo_jit::host_supports_jit()
}

#[cfg(not(feature = "jit"))]
const fn jit_available() -> bool {
    false
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Vm => "vm",
            Self::Jit => "jit",
        })
    }
}

impl std::str::FromStr for Engine {
    type Err = EngineError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "vm" => Ok(Self::Vm),
            "jit" if jit_available() => Ok(Self::Jit),
            "jit" => Err(EngineError::Unavailable),
            _ => Err(EngineError::Invalid),
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    Invalid,
    Unavailable,
    #[cfg(feature = "jit")]
    Compile(std::sync::Arc<mo_jit::JitError>),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("expected engine vm or jit"),
            Self::Unavailable => f.write_str("engine jit is unavailable in this build"),
            #[cfg(feature = "jit")]
            Self::Compile(error) => write!(f, "cannot initialize engine jit: {error}"),
        }
    }
}

impl std::error::Error for EngineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid | Self::Unavailable => None,
            #[cfg(feature = "jit")]
            Self::Compile(error) => Some(error.as_ref()),
        }
    }
}
