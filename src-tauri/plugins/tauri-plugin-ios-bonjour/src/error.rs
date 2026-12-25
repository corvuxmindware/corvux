use serde::{ser::Serializer, Serialize};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the iOS Bonjour plugin is only available on iOS")]
    NotAvailable,

    // Converted by hand below (not `#[from]`) so a rejection keeps its code.
    #[cfg(mobile)]
    #[error("{0}")]
    PluginInvoke(tauri::plugin::mobile::PluginInvokeError),

    /// The native side refused the call. `code` is the code it sent, when it
    /// sent one: a `DNSServiceErrorType` value for a Bonjour failure.
    #[error("{message}{}", code
        .as_deref()
        .map(|c| format!(" (code {c})"))
        .unwrap_or_default())]
    Rejected {
        code: Option<String>,
        message: String,
    },

    /// The plugin did not answer within the call bound (`register` /
    /// `deregister`). An advert may be up.
    #[error("the Bonjour plugin did not answer `{0}` in time")]
    Timeout(&'static str),

    /// The advert was refused before it could reach the plugin.
    #[error("invalid advert: {0}")]
    InvalidAdvert(String),

    /// The plugin confirmed a registration other than the one requested.
    #[error("the Bonjour plugin registered a different service: {0}")]
    Mismatch(String),

    #[error("{0}")]
    Other(String),
}

impl Serialize for Error {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[cfg(mobile)]
impl From<tauri::plugin::mobile::PluginInvokeError> for Error {
    fn from(e: tauri::plugin::mobile::PluginInvokeError) -> Self {
        use tauri::plugin::mobile::PluginInvokeError;
        match e {
            PluginInvokeError::InvokeRejected(rejected) => Error::Rejected {
                code: rejected.code,
                message: rejected
                    .message
                    .unwrap_or_else(|| "the native Bonjour plugin rejected the call".to_string()),
            },
            other => Error::PluginInvoke(other),
        }
    }
}
