use http::StatusCode;

/// A request refused before or while running PHP. The HTTP response carries
/// the status and the message as body, like upstream `ErrRejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    InvalidRequestPath,
    InvalidScriptPath,
    InvalidContentLengthHeader,
    MaxWaitTimeExceeded,
    RequestBodyTooLarge,
}

impl Rejection {
    pub fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequestPath | Self::InvalidContentLengthHeader => StatusCode::BAD_REQUEST,
            Self::InvalidScriptPath => StatusCode::NOT_FOUND,
            Self::MaxWaitTimeExceeded => StatusCode::SERVICE_UNAVAILABLE,
            Self::RequestBodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidRequestPath => "invalid request path",
            Self::InvalidScriptPath => "invalid script path",
            Self::InvalidContentLengthHeader => "invalid Content-Length header",
            Self::MaxWaitTimeExceeded => "maximum request handling time exceeded",
            Self::RequestBodyTooLarge => "request body too large",
        }
    }
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("FrankenPHP is already started")]
    AlreadyStarted,
    #[error("FrankenPHP is only compatible with PHP 8.2+")]
    InvalidPhpVersion,
    #[error("FrankenPHP requires a thread-safe (ZTS) build of PHP")]
    NotZts,
    #[error(
        "FrankenPHP is not compatible with Zend Signals, recompile PHP with the \"--disable-zend-signals\" configuration option"
    )]
    ZendSignals,
    #[error("error creating the main thread")]
    MainThreadCreation,
    #[error("error creating a PHP thread")]
    ThreadCreation,
    #[error("FrankenPHP is not running, call Runtime::init() first")]
    NotRunning,
    #[error("{0}")]
    Rejected(Rejection),
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("unknown worker {0:?}")]
    UnknownWorker(String),
    #[error("split path must contain ASCII characters only")]
    InvalidSplitPath,
}
