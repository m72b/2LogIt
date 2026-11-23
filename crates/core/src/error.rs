use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not determine {0}: environment variable is missing or empty")]
    MissingEnv(&'static str),

    // The path is shown with the user profile redacted: these errors end up
    // in the log.
    #[error(
        "I/O error while {context} ({}): {source}",
        crate::paths::redact_user_profile(.path)
    )]
    Io {
        context: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("failed to parse config file: {0}")]
    ConfigParse(#[from] toml::de::Error),

    #[error("failed to serialize config: {0}")]
    ConfigSerialize(#[from] toml::ser::Error),

    #[error("logging setup failed: {0}")]
    Logging(String),

    #[error("provider '{0}' is already registered")]
    DuplicateProvider(String),

    #[error("provider '{id}' failed: {message}")]
    Provider { id: String, message: String },
}

impl Error {
    pub(crate) fn io(
        context: &'static str,
        path: impl Into<PathBuf>,
    ) -> impl FnOnce(std::io::Error) -> Error {
        let path = path.into();
        move |source| Error::Io {
            context,
            path,
            source,
        }
    }
}
