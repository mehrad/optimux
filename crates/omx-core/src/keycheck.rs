//! Check that a provider API key works, with one call that costs nothing:
//! the provider's "list models" endpoint.
//!
//! Redirects are never followed, so the key only goes to the provider's own
//! host (or the base given in tests).

use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(15);

/// The result of a check, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCheck {
    /// The provider accepted the key.
    Works,
    /// The provider refused the key: wrong, expired or revoked.
    Refused(String),
    /// The check couldn't tell (no network, a proxy, the provider failing).
    Unsure(String),
}

/// Providers omx can check, by the prefix of their model ids.
pub fn can_check(provider: &str) -> bool {
    default_base(provider).is_some()
}

fn default_base(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "openai" => "https://api.openai.com",
        "anthropic" => "https://api.anthropic.com",
        "gemini" => "https://generativelanguage.googleapis.com",
        "deepseek" => "https://api.deepseek.com",
        _ => return None,
    })
}

/// Check `key` for `provider` ("openai", "anthropic", "gemini" or
/// "deepseek"). `base` replaces the provider's address in tests.
pub async fn check(provider: &str, key: &str, base: Option<&str>) -> KeyCheck {
    let Some(default) = default_base(provider) else {
        return KeyCheck::Unsure(format!("omx can't check {provider} keys."));
    };
    let base = base.unwrap_or(default).trim_end_matches('/');
    let key = key.trim();
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .user_agent(concat!("omx/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(e) => return KeyCheck::Unsure(e.to_string()),
    };
    let req = match provider {
        "openai" => client.get(format!("{base}/v1/models")).bearer_auth(key),
        "deepseek" => client.get(format!("{base}/models")).bearer_auth(key),
        "anthropic" => client
            .get(format!("{base}/v1/models"))
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        _ => client
            .get(format!("{base}/v1beta/models"))
            .header("x-goog-api-key", key),
    };
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return KeyCheck::Unsure(format!(
                "couldn't reach the provider ({}). If this machine needs a proxy, set HTTPS_PROXY.",
                short(&e)
            ));
        }
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    match status {
        200..=299 => KeyCheck::Works,
        401 | 403 => KeyCheck::Refused(format!(
            "the provider refused this key ({status}): it's wrong, expired or revoked."
        )),
        // Gemini answers 400 API_KEY_INVALID for a bad key
        400 if body.contains("API_KEY_INVALID") => KeyCheck::Refused(
            "the provider refused this key (400): it's wrong, expired or revoked.".into(),
        ),
        _ => KeyCheck::Unsure(format!("the provider answered {status}.")),
    }
}

fn short(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "it took too long".into()
    } else if e.is_connect() {
        "no connection".into()
    } else {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn serve(status: &str, body: &str) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let log = seen.clone();
        let resp = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            *log.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let _ = s.write_all(resp.as_bytes());
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn each_provider_gets_its_own_request() {
        for (provider, path, header) in [
            ("openai", "get /v1/models ", "authorization: bearer sk-key"),
            ("deepseek", "get /models ", "authorization: bearer sk-key"),
            ("anthropic", "get /v1/models ", "x-api-key: sk-key"),
            ("gemini", "get /v1beta/models ", "x-goog-api-key: sk-key"),
        ] {
            let (base, seen) = serve("200 OK", r#"{"data": []}"#);
            assert_eq!(
                check(provider, " sk-key\n", Some(&base)).await,
                KeyCheck::Works
            );
            let req = seen.lock().unwrap().clone();
            assert!(req.starts_with(path), "{provider}: {req}");
            assert!(req.contains(header), "{provider}: {req}");
        }
    }

    #[tokio::test]
    async fn refused_and_unsure() {
        let (base, _) = serve("401 Unauthorized", "{}");
        assert!(matches!(
            check("openai", "k", Some(&base)).await,
            KeyCheck::Refused(_)
        ));
        let (base, _) = serve(
            "400 Bad Request",
            r#"{"error": {"details": [{"reason": "API_KEY_INVALID"}]}}"#,
        );
        assert!(matches!(
            check("gemini", "k", Some(&base)).await,
            KeyCheck::Refused(_)
        ));
        let (base, _) = serve("503 Service Unavailable", "{}");
        assert_eq!(
            check("deepseek", "k", Some(&base)).await,
            KeyCheck::Unsure("the provider answered 503.".into())
        );
        // a redirect is not followed: the key stays with the first host
        let (base, _) = serve("302 Found", "");
        assert_eq!(
            check("openai", "k", Some(&base)).await,
            KeyCheck::Unsure("the provider answered 302.".into())
        );
        assert!(matches!(
            check("openai", "k", Some("http://127.0.0.1:1")).await,
            KeyCheck::Unsure(_)
        ));
        assert!(!can_check("acme"));
    }
}
