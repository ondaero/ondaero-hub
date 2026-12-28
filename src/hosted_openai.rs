// SPDX-License-Identifier: GPL-3.0-or-later
use crate::py::Object;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request, StatusCode,
    header::{self, HeaderValue},
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{io::Read, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::Mutex,
};

const HOST: &str = "api.openai.com";
const PATH: &str = "/v1/chat/completions";
const MODEL: &str = "gpt-6-luna";
/// The model reasons unless told not to, and that would spend the answer's tokens and time.
const REASONING: &str = "none";
const OUTPUT_LIMIT: usize = 32 * 1024;
const TEXT_LIMIT: usize = 4000;
/// The person the hosted assistant answers, by the environment variable that sets it: the first one set wins.
const PERSON_SETTINGS: [&str; 2] = ["ONDAERO_HUB_ASSISTANT_OPENAI_PERSON", "ONDAERO_ASSISTANT_OPENAI_PERSON"];

pub(crate) struct Hosted {
    person: String,
    auth: HeaderValue,
    history: Mutex<Vec<Value>>,
}

impl Hosted {
    pub(crate) fn from_systemd(plain: bool) -> Result<Option<Self>, &'static str> {
        // `ONDAERO_ASSISTANT_OPENAI_PERSON` was its first name and still works.
        let Some(person) = PERSON_SETTINGS.iter().find_map(std::env::var_os) else {
            return Ok(None);
        };
        if plain {
            return Err("hosted assistant requires the plain device listener to be disabled");
        }
        let person = person.into_string().map_err(|_| "invalid assistant person mapping")?;
        let directory =
            std::env::var_os("CREDENTIALS_DIRECTORY").ok_or("assistant credential directory unavailable")?;
        Self::load(person, Path::new(&directory)).map(Some)
    }

    fn load(person: String, directory: &Path) -> Result<Self, &'static str> {
        if person.is_empty()
            || person.len() > 128
            || !person
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("invalid assistant person mapping");
        }
        if !directory.is_absolute() {
            return Err("invalid assistant credential directory");
        }
        let path = directory.join("ondaero-openai");
        let meta = std::fs::symlink_metadata(&path).map_err(|_| "assistant credential unavailable")?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > 4096 {
            return Err("invalid assistant credential file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err("assistant credential file permissions too broad");
            }
        }
        #[cfg(not(unix))]
        if !cfg!(test) {
            return Err("protected hosted assistant provisioning requires Linux systemd");
        }
        let mut key = String::new();
        std::fs::File::open(&path)
            .map_err(|_| "assistant credential unavailable")?
            .take(4097)
            .read_to_string(&mut key)
            .map_err(|_| "invalid assistant credential")?;
        let key = key.trim();
        if key.len() < 8
            || key.len() > 4096
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("invalid assistant credential");
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| "invalid assistant credential")?;
        auth.set_sensitive(true);
        Ok(Self {
            person,
            auth,
            history: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn owns(&self, person: &str) -> bool {
        self.person == person
    }

    pub(crate) async fn handle(&self, msg: &Object) -> Option<Value> {
        let id = msg
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 80)?;
        let fail = |error| Some(json!({"t":"assistant_chat_result","request_id":id,"ok":false,"error":error}));
        if msg
            .keys()
            .any(|k| !["t", "op", "request_id", "text"].contains(&k.as_str()))
        {
            return fail("invalid");
        }
        let op = msg.get("op").and_then(Value::as_str);
        if op == Some("capabilities") && !msg.contains_key("text") {
            return Some(
                json!({"t":"assistant_chat_result","request_id":id,"ok":true,"configured":true,"provider":"openai"}),
            );
        }
        let Ok(mut history) = self.history.try_lock() else {
            return fail("busy");
        };
        match op {
            Some("history") if !msg.contains_key("text") => (),
            Some("send") => {
                let Some(text) = msg
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty() && t.len() <= TEXT_LIMIT)
                else {
                    return fail("invalid");
                };
                let turn = json!({"role":"user","content":text});
                let mut context = history.clone();
                context.push(turn.clone());
                let Ok(Ok(answer)) =
                    tokio::time::timeout(Duration::from_secs(15), complete(self.auth.clone(), context)).await
                else {
                    return fail("provider_unavailable");
                };
                history.push(turn);
                history.push(json!({"role":"assistant","content":answer}));
                if history.len() > 20 {
                    history.drain(..2);
                }
            }
            _ => return fail("invalid"),
        }
        let messages: Vec<_> = history
            .iter()
            .map(|m| json!({"role":m["role"],"text":m["content"]}))
            .collect();
        Some(json!({"t":"assistant_chat_result","request_id":id,"ok":true,"messages":messages}))
    }
}

async fn complete(auth: HeaderValue, context: Vec<Value>) -> Result<String, ()> {
    let tcp = TcpStream::connect((HOST, 443)).await.map_err(|_| ())?;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| ())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(rustls_pki_types::ServerName::try_from(HOST).map_err(|_| ())?, tcp)
        .await
        .map_err(|_| ())?;
    exchange(tls, auth, context).await
}

async fn exchange(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    auth: HeaderValue,
    context: Vec<Value>,
) -> Result<String, ()> {
    let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|_| ())?;
    let pump = tokio::spawn(connection);
    let guard = pump.abort_handle();
    struct Guard(tokio::task::AbortHandle);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _guard = Guard(guard);
    let body = json!({"model":MODEL,"messages":context,"reasoning_effort":REASONING,"max_completion_tokens":500,"store":false});
    let req = Request::post(PATH)
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, auth)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .map_err(|_| ())?;
    let res = client.send_request(req).await.map_err(|_| ())?;
    if res.status() != StatusCode::OK {
        return Err(());
    }
    let bytes = Limited::new(res.into_body(), OUTPUT_LIMIT)
        .collect()
        .await
        .map_err(|_| ())?
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
    json["choices"][0]["message"]["content"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= TEXT_LIMIT)
        .map(str::to_owned)
        .ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provisioning_requires_exact_local_file_and_valid_person() {
        let holder = tempfile::tempdir().unwrap();
        let path = holder.path().join("ondaero-openai");
        assert!(Hosted::load("actor-a".into(), holder.path()).is_err());
        std::fs::write(&path, "mock-secret-only").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(Hosted::load("actor-a".into(), holder.path()).is_err());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        assert!(Hosted::load("../other".into(), holder.path()).is_err());
        let h = Hosted::load("actor-a".into(), holder.path()).unwrap();
        assert!(h.auth.is_sensitive() && h.owns("actor-a") && !h.owns("actor-b"));
    }

    #[tokio::test]
    async fn mocked_http_uses_fixed_route_rejects_redirects_and_never_returns_key() {
        for redirect in [false, true] {
            let (client, server) = tokio::io::duplex(8192);
            let service = hyper::service::service_fn(move |r: Request<hyper::body::Incoming>| async move {
                assert_eq!(r.method(), "POST");
                assert_eq!(r.uri().path(), "/v1/chat/completions");
                assert_eq!(r.headers()[header::HOST], HOST);
                assert_eq!(r.headers()[header::AUTHORIZATION], "Bearer test-token-only");
                let b = r.into_body().collect().await.unwrap().to_bytes();
                let j: Value = serde_json::from_slice(&b).unwrap();
                assert_eq!(j["model"], "gpt-6-luna");
                assert_eq!(j["reasoning_effort"], "none");
                assert_eq!(j["max_completion_tokens"], 500);
                assert_eq!(j["store"], false);
                assert_eq!(j["messages"], json!([{"role":"user","content":"synthetic"}]));
                let status = if redirect {
                    StatusCode::TEMPORARY_REDIRECT
                } else {
                    StatusCode::OK
                };
                Ok::<_, std::convert::Infallible>(
                    hyper::Response::builder()
                        .status(status)
                        .header(header::LOCATION, "https://untrusted.invalid/")
                        .body(Full::new(Bytes::from_static(
                            br#"{"choices":[{"message":{"content":"mock only"}}]}"#,
                        )))
                        .unwrap(),
                )
            });
            let thread = tokio::spawn(async move {
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(server), service)
                    .await
            });
            let result = exchange(
                client,
                HeaderValue::from_static("Bearer test-token-only"),
                vec![json!({"role":"user","content":"synthetic"})],
            )
            .await;
            if redirect {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), "mock only");
            }
            let _ = thread.await.unwrap();
        }
    }
}
