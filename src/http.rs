//! The HTTPS client shared by the bank providers. Requests and responses can carry
//! identifiers and financial data, so diagnostics name the kind of failure and the
//! HTTP status but never the URL, headers or body.

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{
    blocking::{Client, Request},
    redirect,
};
use serde_json::Value;
use std::time::Duration;

/// A client that refuses plain HTTP and redirects, which could forward credentials.
pub(crate) fn client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .https_only(true)
        .redirect(redirect::Policy::none())
        .timeout(timeout)
        .build()
        .context("cannot initialize the HTTPS client")
}

/// Describe a transport failure without its URL.
pub(crate) fn failure(service: &str, error: &reqwest::Error) -> anyhow::Error {
    let kind = if error.is_timeout() {
        "timed out, the provider may still have processed the request"
    } else if error.is_connect() {
        "could not connect"
    } else if error.is_decode() || error.is_body() {
        "returned an unreadable response"
    } else if error.is_builder() {
        "request could not be built"
    } else {
        "request failed"
    };
    anyhow!("{service} {kind}")
}

/// Send a request and decode a successful JSON response.
pub(crate) fn json(service: &str, client: &Client, request: Request) -> Result<Value> {
    let response = client.execute(request).map_err(|e| failure(service, &e))?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "{service} failed with HTTP {}",
        status.as_u16()
    );
    response.json().map_err(|e| failure(service, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_plain_http_before_any_connection() -> Result<()> {
        let client = client(Duration::from_secs(1))?;
        let request = client.get("http://example.invalid/private-path").build()?;
        let error = json("Example", &client, request).unwrap_err().to_string();
        assert!(error.starts_with("Example "), "{error}");
        assert!(!error.contains("private-path"), "{error}");
        Ok(())
    }

    #[test]
    fn names_a_refused_connection_without_the_url() -> Result<()> {
        let client = client(Duration::from_secs(5))?;
        // nothing listens on the loopback discard port
        let request = client.get("https://127.0.0.1:9/private-path").build()?;
        let error = json("Example", &client, request).unwrap_err().to_string();
        assert_eq!(error, "Example could not connect");
        Ok(())
    }
}
