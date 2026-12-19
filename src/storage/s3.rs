// SPDX-License-Identifier: GPL-3.0-or-later
//! The few requests of the S3 API the hub needs (put, get, head, delete, list), signed with AWS Signature Version 4:
//! AWS S3, MinIO, Ceph, Cloudflare R2, Backblaze B2 and the like. Buckets are named in the path, as all of them take.

use std::path::Path;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use ring::{digest, hmac};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use super::Kept;

/// The SHA-256 of nothing.
const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// For an answer to begin, and for a connection.
const ANSWER: Duration = Duration::from_secs(60);
const CONNECT: Duration = Duration::from_secs(10);
const LIST_MAX: usize = 8 * 1024 * 1024;
const TRIES: u32 = 3;

#[derive(Clone)]
pub struct S3Config {
    /// `https://s3.example.com` (no bucket in it).
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Before every key (`ondaero/`), or nothing.
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

type Sender = hyper::client::conn::http1::SendRequest<Body>;

pub struct Bucket {
    config: S3Config,
    host: String,
    /// `host` with its port, as `Host` says it.
    authority: String,
    port: u16,
    tls: Option<tokio_rustls::TlsConnector>,
}

fn failed(what: impl Into<String>) -> std::io::Error {
    std::io::Error::other(format!("the file storage: {}", what.into()))
}

/// As SigV4 wants it: everything but letters, digits and `-._~` escaped.
fn escaped(text: &str, keep_slash: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            b'/' if keep_slash => out.push('/'),
            byte => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn mac(key: &[u8], text: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), text.as_bytes())
        .as_ref()
        .to_vec()
}

/// What a request is signed with. `headers` are lower case and in order; `time` is `20130524T000000Z`.
struct Signed<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    headers: &'a [(&'a str, String)],
    body: &'a str,
    time: &'a str,
}

impl Signed<'_> {
    fn authorization(&self, config: &S3Config) -> String {
        let listed: String = self
            .headers
            .iter()
            .map(|(name, value)| format!("{name}:{}\n", value.trim()))
            .collect();
        let names = self.headers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(";");
        let request = format!(
            "{}\n{}\n{}\n{listed}\n{names}\n{}",
            self.method, self.path, self.query, self.body
        );
        let day = &self.time[..8];
        let scope = format!("{day}/{}/s3/aws4_request", config.region);
        let hashed = hex::encode(digest::digest(&digest::SHA256, request.as_bytes()));
        let to_sign = format!("AWS4-HMAC-SHA256\n{}\n{scope}\n{hashed}", self.time);
        let key = mac(format!("AWS4{}", config.secret_key).as_bytes(), day);
        let key = mac(&mac(&mac(&key, &config.region), "s3"), "aws4_request");
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
            config.access_key,
            hex::encode(mac(&key, &to_sign))
        )
    }
}

impl Bucket {
    pub fn new(config: S3Config) -> Result<Bucket, String> {
        let wrong = || format!("ONDAERO_HUB_S3_ENDPOINT is not an address: {}", config.endpoint);
        let url = url::Url::parse(&config.endpoint).map_err(|_| wrong())?;
        let host = url.host_str().ok_or_else(wrong)?.to_string();
        if url.path() != "/" || url.query().is_some() || !url.username().is_empty() {
            return Err(wrong());
        }
        let tls = match url.scheme() {
            "https" => Some(crate::api::tls_connector()),
            // Without TLS only to this computer or a service beside the hub (a name with no dots, as in Compose).
            "http" if host == "127.0.0.1" || host == "[::1]" || !host.contains(['.', ':']) => None,
            "http" => return Err("ONDAERO_HUB_S3_ENDPOINT needs https:// to reach another computer".into()),
            _ => return Err(wrong()),
        };
        let port = url.port_or_known_default().ok_or_else(wrong)?;
        let authority = url.port().map_or(host.clone(), |port| format!("{host}:{port}"));
        Ok(Bucket {
            config,
            host,
            authority,
            port,
            tls,
        })
    }

    async fn connect(&self) -> std::io::Result<Sender> {
        let host = self.host.trim_matches(['[', ']']);
        let tcp = TcpStream::connect((host, self.port)).await?;
        let _ = tcp.set_nodelay(true);
        let unhappy = |error: hyper::Error| failed(error.to_string());
        Ok(match &self.tls {
            Some(tls) => {
                let name =
                    rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| failed("a bad host name"))?;
                let stream = tls.connect(name, tcp).await?;
                let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(unhappy)?;
                tokio::spawn(connection);
                sender
            }
            None => {
                let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
                    .await
                    .map_err(unhappy)?;
                tokio::spawn(connection);
                sender
            }
        })
    }

    /// One request; `key` without the prefix, `query` already escaped and in order.
    async fn ask(
        &self,
        method: &Method,
        key: Option<&str>,
        query: &str,
        range: Option<&str>,
        sha256: &str,
        body: (Body, u64),
    ) -> std::io::Result<hyper::Response<Incoming>> {
        let path = match key {
            Some(key) => format!(
                "/{}/{}",
                escaped(&self.config.bucket, false),
                escaped(&format!("{}{key}", self.config.prefix), true)
            ),
            None => format!("/{}", escaped(&self.config.bucket, false)),
        };
        let time = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = vec![("host", self.authority.clone())];
        if let Some(range) = range {
            headers.push(("range", range.to_string()));
        }
        headers.push(("x-amz-content-sha256", sha256.to_string()));
        headers.push(("x-amz-date", time.clone()));
        let authorization = Signed {
            method: method.as_str(),
            path: &path,
            query,
            headers: &headers,
            body: sha256,
            time: &time,
        }
        .authorization(&self.config);
        let address = if query.is_empty() {
            path.clone()
        } else {
            format!("{path}?{query}")
        };
        let mut request = hyper::Request::builder().method(method.clone()).uri(address);
        for (name, value) in &headers {
            request = request.header(*name, value);
        }
        let request = request
            .header("authorization", authorization)
            .header("content-length", body.1)
            .body(body.0)
            .map_err(|_| failed("a bad request"))?;
        let mut sender = tokio::time::timeout(CONNECT, self.connect())
            .await
            .map_err(|_| failed("it does not answer"))??;
        // As long as a slow line needs for the body, and then for the answer.
        let patience = ANSWER + Duration::from_secs(body.1 / (256 * 1024));
        tokio::time::timeout(patience, sender.send_request(request))
            .await
            .map_err(|_| failed("it took too long"))?
            .map_err(|error| failed(error.to_string()))
    }

    /// `ask` with no body, again a little later if the service is busy or the line broke.
    async fn ask_again(
        &self,
        method: Method,
        key: Option<&str>,
        query: &str,
        range: Option<&str>,
    ) -> std::io::Result<hyper::Response<Incoming>> {
        let mut tries = 1;
        loop {
            let answer = self.ask(&method, key, query, range, EMPTY, (Body::empty(), 0)).await;
            let busy = match &answer {
                Ok(answer) => answer.status().is_server_error(),
                Err(_) => true,
            };
            if !busy || tries >= TRIES {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(200 << tries)).await;
            tries += 1;
        }
    }

    /// Puts the file at `path` under `key`; the service checks its SHA-256 as it takes it.
    pub async fn put(&self, key: &str, path: &Path, size: u64, sha256: &str) -> std::io::Result<()> {
        let mut tries = 1;
        loop {
            let file = tokio::fs::File::open(path).await?;
            let chunks = futures_util::stream::try_unfold(file, |mut file| async move {
                let mut chunk = vec![0; 64 * 1024];
                let read = file.read(&mut chunk).await?;
                chunk.truncate(read);
                Ok::<_, std::io::Error>((read > 0).then(|| (Bytes::from(chunk), file)))
            });
            let body = (Body::from_stream(chunks.boxed()), size);
            match self.ask(&Method::PUT, Some(key), "", None, sha256, body).await {
                Ok(answer) if answer.status().is_success() => return Ok(()),
                Ok(answer) if !answer.status().is_server_error() || tries >= TRIES => {
                    return Err(failed(format!("it answered {} to a file", answer.status().as_u16())));
                }
                Err(error) if tries >= TRIES => return Err(error),
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(200 << tries)).await;
            tries += 1;
        }
    }

    /// The object as an answer (the range of `headers`, if any); `None` if it is not there.
    pub async fn get(&self, key: &str, headers: &HeaderMap) -> std::io::Result<Option<Response>> {
        // One range only, as the folder's side gives.
        let range = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .filter(|range| range.starts_with("bytes=") && !range.contains(',') && range.is_ascii());
        let answer = self.ask_again(Method::GET, Some(key), "", range).await?;
        let status = answer.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() && status != StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(failed(format!("it answered {}", status.as_u16())));
        }
        let (parts, body) = answer.into_parts();
        let mut response = Response::new(if status.is_success() {
            Body::new(body)
        } else {
            Body::empty()
        });
        *response.status_mut() = status;
        let mut passed = vec![header::CONTENT_RANGE, header::ETAG, header::LAST_MODIFIED];
        if status.is_success() {
            passed.push(header::CONTENT_LENGTH);
        }
        for name in passed {
            if let Some(value) = parts.headers.get(&name) {
                response.headers_mut().insert(name, value.clone());
            }
        }
        response
            .headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        Ok(Some(response))
    }

    pub async fn size(&self, key: &str) -> std::io::Result<Option<u64>> {
        let answer = self.ask_again(Method::HEAD, Some(key), "", None).await?;
        match answer.status() {
            StatusCode::NOT_FOUND => Ok(None),
            status if status.is_success() => Ok(answer
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())),
            status => Err(failed(format!("it answered {}", status.as_u16()))),
        }
    }

    pub async fn delete(&self, key: &str) -> std::io::Result<()> {
        let answer = self.ask_again(Method::DELETE, Some(key), "", None).await?;
        let status = answer.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(failed(format!("it answered {} to a removal", status.as_u16())))
        }
    }

    /// Everything under `folder`, its ids without it.
    pub async fn list(&self, folder: &str) -> std::io::Result<Vec<Kept>> {
        let prefix = format!("{}{folder}", self.config.prefix);
        let mut kept = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut query = String::new();
            if let Some(token) = &after {
                query = format!("continuation-token={}&", escaped(token, false));
            }
            query += &format!("list-type=2&max-keys=1000&prefix={}", escaped(&prefix, false));
            let answer = self.ask_again(Method::GET, None, &query, None).await?;
            if !answer.status().is_success() {
                return Err(failed(format!("it answered {} to a list", answer.status().as_u16())));
            }
            let body = Limited::new(answer.into_body(), LIST_MAX)
                .collect()
                .await
                .map_err(|_| failed("its list broke off"))?
                .to_bytes();
            let text = std::str::from_utf8(&body).map_err(|_| failed("its list is not text"))?;
            kept.extend(listed(text, &prefix)?);
            after = element(text, "NextContinuationToken").filter(|token| !token.is_empty());
            if after.is_none() {
                return Ok(kept);
            }
        }
    }
}

/// The text of the first `<name>` in `xml`.
fn element(xml: &str, name: &str) -> Option<String> {
    let from = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let to = from + xml[from..].find(&format!("</{name}>"))?;
    Some(
        xml[from..to]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&"),
    )
}

fn listed(xml: &str, prefix: &str) -> std::io::Result<Vec<Kept>> {
    let mut kept = Vec::new();
    for part in xml.split("<Contents>").skip(1) {
        let part = part.split("</Contents>").next().unwrap_or_default();
        let (Some(key), Some(size), Some(at)) = (
            element(part, "Key"),
            element(part, "Size").and_then(|size| size.parse().ok()),
            element(part, "LastModified").and_then(|at| at.parse::<jiff::Timestamp>().ok()),
        ) else {
            return Err(failed("a list it gave cannot be read"));
        };
        if let Some(id) = key.strip_prefix(prefix) {
            kept.push(Kept {
                id: id.to_string(),
                size,
                at: SystemTime::UNIX_EPOCH + Duration::from_millis(at.as_millisecond().max(0) as u64),
            });
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example of AWS's documentation ("Authenticating Requests: Using the Authorization Header", GET Object).
    #[test]
    fn it_signs_as_aws_documents() {
        let config = S3Config {
            endpoint: "https://examplebucket.s3.amazonaws.com".into(),
            region: "us-east-1".into(),
            bucket: "examplebucket".into(),
            prefix: String::new(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        };
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com".to_string()),
            ("range", "bytes=0-9".to_string()),
            ("x-amz-content-sha256", EMPTY.to_string()),
            ("x-amz-date", "20130524T000000Z".to_string()),
        ];
        let signed = Signed {
            method: "GET",
            path: "/test.txt",
            query: "",
            headers: &headers,
            body: EMPTY,
            time: "20130524T000000Z",
        }
        .authorization(&config);
        assert!(
            signed.ends_with("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"),
            "{signed}"
        );
    }

    #[test]
    fn a_list_is_read() {
        let xml = "<ListBucketResult><Contents><Key>o/files/ab-1</Key><LastModified>2026-01-02T03:04:05.000Z\
                   </LastModified><Size>12</Size></Contents><NextContinuationToken>a&amp;b</NextContinuationToken>\
                   </ListBucketResult>";
        let kept = listed(xml, "o/files/").unwrap();
        assert_eq!((kept.len(), kept[0].id.as_str(), kept[0].size), (1, "ab-1", 12));
        assert_eq!(element(xml, "NextContinuationToken").as_deref(), Some("a&b"));
        assert!(listed("<Contents><Key>x</Key></Contents>", "").is_err());
    }

    #[test]
    fn only_a_service_beside_the_hub_goes_without_tls() {
        let at = |endpoint: &str| {
            Bucket::new(S3Config {
                endpoint: endpoint.into(),
                region: "r".into(),
                bucket: "b".into(),
                prefix: String::new(),
                access_key: "a".into(),
                secret_key: "s".into(),
            })
            .is_ok()
        };
        assert!(at("https://s3.example.com") && at("http://minio:9000") && at("http://127.0.0.1:9000"));
        assert!(!at("http://s3.example.com") && !at("https://s3.example.com/bucket") && !at("ftp://x"));
    }
}
