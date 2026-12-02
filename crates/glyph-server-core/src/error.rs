use glyph_errors::{codes, from_api_error};
use glyph_protocol::ApiError;

/// An HTTP status plus the protocol's JSON error body.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiErr {
    pub status: u16,
    pub body: ApiError,
}

impl ApiErr {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        let error_code = Some(from_api_error(status, code, None).into_owned());
        Self {
            status,
            body: ApiError {
                code: code.into(),
                message: message.into(),
                error_code,
                retry_after_s: None,
            },
        }
    }

    pub fn with_gx(status: u16, code: &str, gx_code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: ApiError {
                code: code.into(),
                message: message.into(),
                error_code: Some(gx_code.into()),
                retry_after_s: None,
            },
        }
    }

    pub fn with_retry(status: u16, code: &str, message: impl Into<String>, retry_after_s: u64) -> Self {
        let error_code = Some(from_api_error(status, code, None).into_owned());
        Self {
            status,
            body: ApiError {
                code: code.into(),
                message: message.into(),
                error_code,
                retry_after_s: Some(retry_after_s),
            },
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "bad_request", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "not_found", message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(503, "provider_unavailable", message)
    }

    pub fn rate_limited(retry_after_s: u64) -> Self {
        Self {
            status: 429,
            body: ApiError {
                code: "rate_limited".into(),
                message: "too many requests".into(),
                error_code: Some(codes::GX_SRV_005.into()),
                retry_after_s: Some(retry_after_s),
            },
        }
    }
}
