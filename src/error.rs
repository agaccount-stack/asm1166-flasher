use crate::session::SessionError;

/// Every way in which a command can end badly, by exit code.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Something did not work. The flash chip is as it was.
    #[error("{0}")]
    Failed(String),
    /// A rule of this tool or the user said no. The flash chip is as it was.
    #[error("{0}")]
    Refused(String),
    /// The flash chip was changed, but the run did not end as it should.
    #[error("{0}")]
    Changed(String),
}

impl Error {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Failed(_) => 1,
            Self::Refused(_) => 2,
            Self::Changed(_) => 3,
        }
    }

    pub fn refused(reason: impl Into<String>) -> Self {
        Self::Refused(reason.into())
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        Self::Failed(reason.into())
    }
}

impl From<SessionError> for Error {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::NotFree(_) => Self::refused(format!(
                "{error}. Switch the PC off completely, start it again and run the command again"
            )),
            other => Self::failed(other.to_string()),
        }
    }
}
