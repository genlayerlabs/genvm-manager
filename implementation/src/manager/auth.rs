use super::{bad_request, error_response, modules};
use axum::{
    body::Bytes,
    extract::{FromRequest, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha3::Digest as _;
use subtle::ConstantTimeEq as _;

const TOKEN_ENV: &str = "GVM_MANAGER_AUTH_TOKEN";

#[derive(Clone)]
pub(super) struct Token([u8; 32]);

impl Token {
    pub(super) fn take_from_env() -> anyhow::Result<Option<Self>> {
        let value = std::env::var(TOKEN_ENV);
        // Child processes and config templates must not inherit the token
        std::env::remove_var(TOKEN_ENV);
        match value {
            Ok(value) if !value.is_empty() => {
                anyhow::ensure!(
                    value.bytes().all(|b| b.is_ascii_graphic()),
                    "{TOKEN_ENV} must contain only visible ASCII characters"
                );
                Ok(Some(Self::new(&value)))
            }
            Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => anyhow::bail!("invalid {TOKEN_ENV}"),
        }
    }

    fn new(value: &str) -> Self {
        Self(sha3::Sha3_256::digest(value.as_bytes()).into())
    }

    fn accepts(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        let Some((scheme, value)) = value.to_str().ok().and_then(|v| v.split_once(' ')) else {
            return false;
        };
        // Compare fixed-size digests so a length mismatch takes the same comparison path.
        scheme.eq_ignore_ascii_case("Bearer")
            && bool::from(self.0.ct_eq(&Self::new(value.trim_start_matches(' ')).0))
    }
}

#[derive(Clone, Copy)]
struct Authenticated;

pub(super) async fn authenticate(
    State(token): State<Option<Token>>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(token) = token {
        if !token.accepts(request.headers()) {
            let mut response = error_response(StatusCode::UNAUTHORIZED, "Unauthorized");
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return response;
        }
        request.extensions_mut().insert(Authenticated);
    }
    request.headers_mut().remove(header::AUTHORIZATION);
    next.run(request).await
}

// Both start and restart can load scripts. Only an authenticated caller may override the installed files.
impl<S: Send + Sync> FromRequest<S> for modules::StartRequest {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let authenticated = request.extensions().get::<Authenticated>().is_some();
        let body = Bytes::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let req: Self = serde_json::from_slice(&body).map_err(|e| bad_request(e.into()))?;
        if !authenticated && !req.config.is_null() {
            return Err(error_response(
                StatusCode::FORBIDDEN,
                "custom module config requires manager authentication",
            ));
        }
        Ok(req)
    }
}

#[cfg(test)]
#[path = "auth_test.rs"]
mod tests;
