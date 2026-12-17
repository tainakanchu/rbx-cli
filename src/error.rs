// SPDX-License-Identifier: GPL-2.0-or-later
//! The one error type commands return, carrying its protocol code.

use crate::protocol::ErrorCode;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Option<serde_json::Value>,
}

pub type CliResult<T> = Result<T, CliError>;

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    #[must_use]
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorCode::Cancelled, "Cancelled.")
    }

    pub fn io(context: &str, error: &std::io::Error) -> Self {
        let code = if error.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::NotFound
        } else {
            ErrorCode::Io
        };
        Self::new(code, format!("{context}: {error}"))
    }
}

impl From<rbl_export::ExportError> for CliError {
    fn from(error: rbl_export::ExportError) -> Self {
        use rbl_export::ExportError as E;
        let code = match &error {
            E::Cancelled => ErrorCode::Cancelled,
            E::NotADirectory(_) => ErrorCode::NotFound,
            E::DeviceGone => ErrorCode::DeviceGone,
            E::Conflict(_) => ErrorCode::Conflict,
            E::Empty => ErrorCode::InvalidRequest,
            // A published generation that did not check out, rolled back (or
            // needing recovery): rbxport reported these as conflicts before
            // it typed them, and still prints them so. See
            // `conflict::classify_publication`.
            E::Publication(_) => ErrorCode::Conflict,
            // A device's `exportLibrary.db` that cannot be read. `usb export`
            // turns this into a conflict (see `export::conflict_error`);
            // elsewhere (`usb inspect`/`verify`, rbx-cli's own read-back
            // after an export) it stays `internal`, as rbxport's earlier
            // untyped error was.
            E::OneLibraryRead(_) | E::OneLibrary(_) => ErrorCode::Internal,
            E::Io(e) | E::AudioSourceIo(e) | E::TrackSourceIo { source: e, .. }
                if e.kind() == std::io::ErrorKind::NotFound =>
            {
                ErrorCode::NotFound
            }
            E::Io(_) | E::AudioSourceIo(_) | E::TrackSourceIo { .. } => ErrorCode::Io,
            // A source in a format rbxport cannot read as audio.
            E::AudioProbe(_) => ErrorCode::Unsupported,
        };
        let details = match &error {
            E::Conflict(message) => Some(crate::conflict::classify(message).to_value()),
            E::Publication(publication) => {
                Some(crate::conflict::classify_publication(publication).to_value())
            }
            _ => None,
        };
        Self {
            code,
            message: error.to_string(),
            details,
        }
    }
}
