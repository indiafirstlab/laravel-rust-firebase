//! Errors returned by every Firebase service.

use std::error::Error;
use std::fmt;

use laravel::errors::Status;
use laravel::http::client;
use serde_json::Value;

/// A `Result` whose error is a [`FirebaseError`].
pub type Result<T, E = FirebaseError> = std::result::Result<T, E>;

/// Something went wrong talking to Firebase or checking a token.
///
/// Returned from a handler with `?`, each variant responds with a sensible status: an invalid
/// token is `401`, while Firebase refusing a request or being unreachable is `502` or `503`.
#[derive(Debug, thiserror::Error, Status)]
pub enum FirebaseError {
    /// Firebase answered with an error, such as `EMAIL_EXISTS`.
    #[error(transparent)]
    #[status(502)]
    Api(Box<ApiError>),

    /// The request never got an answer: Firebase was unreachable or timed out.
    #[error("couldn't reach Firebase: {0}")]
    #[status(503)]
    Connection(#[source] Box<client::Error>),

    /// Firebase's answer wasn't what the package expected.
    #[error("couldn't read Firebase's response: {0}")]
    #[status(502)]
    Decode(String),

    /// An ID token, session cookie or App Check token is malformed, expired, forged, revoked, or
    /// meant for another project.
    #[error("the Firebase token is invalid: {0}")]
    #[status(401)]
    InvalidToken(String),

    /// A setting is missing, or the credentials can't be read.
    #[error("Firebase isn't configured: {0}")]
    #[status(503)]
    NotConfigured(String),

    /// A value can't be sent to Firebase, such as an empty user ID.
    #[error("{0}")]
    InvalidArgument(String),
}

/// The error Firebase answered with.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// Laravel's queue reads the status from here, to know whether trying again can help.
    response: client::Error,
    /// The HTTP status.
    pub status: u16,
    /// Firebase's error code, such as `EMAIL_EXISTS`, `UNREGISTERED` or `NOT_FOUND`.
    pub code: String,
    /// A human readable description of the problem.
    pub message: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            status,
            code,
            message,
            ..
        } = self;

        write!(f, "Firebase returned {status} {code}: {message}")
    }
}

impl Error for ApiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.response)
    }
}

impl FirebaseError {
    /// The error Firebase answered with, if it answered with one.
    pub fn api(&self) -> Option<&ApiError> {
        match self {
            Self::Api(error) => Some(error),
            _ => None,
        }
    }

    /// Firebase's error code, such as `EMAIL_EXISTS`.
    pub fn code(&self) -> Option<&str> {
        self.api().map(|error| error.code.as_str())
    }

    /// Whether Firebase answered `404`.
    pub fn is_not_found(&self) -> bool {
        self.api().is_some_and(|error| error.status == 404)
    }

    pub(crate) fn from_response(response: client::Response) -> Self {
        let body = response.json::<Value>().unwrap_or_default();
        let (code, message) = read(&body, &response.text());

        Self::Api(Box::new(ApiError {
            status: response.status().as_u16(),
            code,
            message,
            response: client::Error::Status(Box::new(response)),
        }))
    }
}

/// Read the code and message from any of the shapes Google's APIs answer errors in.
fn read(body: &Value, text: &str) -> (String, String) {
    // Firestore's streaming methods wrap the error in an array.
    let error = match &body[0]["error"] {
        Value::Null => &body["error"],
        error => error,
    };

    // OAuth, the Instance ID API and the Realtime Database answer `{"error": "text"}`.
    if let Some(code) = error.as_str() {
        let message = body["error_description"].as_str().unwrap_or(code);

        return (code.to_owned(), message.to_owned());
    }

    let message = error["message"].as_str().unwrap_or(text);

    // Messaging puts its own code in the details...
    let detail = error["details"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|detail| detail["errorCode"].as_str());

    // ...and Auth starts the message with one: `WEAK_PASSWORD : Password should be...`.
    let leading = message.split([' ', ':']).next().filter(|word| {
        word.contains('_') && word.chars().all(|c| c.is_ascii_uppercase() || c == '_')
    });

    let code = detail
        .or(leading)
        .or(error["status"].as_str())
        .unwrap_or("UNKNOWN");

    (code.to_owned(), message.chars().take(500).collect())
}
