// SPDX-License-Identifier: GPL-3.0-or-later
//! Requests to calendar servers people name themselves: on a cloud hub only https and only public addresses, so the
//! hub is no way into the network it stands in; a few megabytes, a few seconds. What went wrong is said without the
//! address, the password or the answer.

use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use tokio::net::TcpStream;
use url::Url;

const LIMIT: usize = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(25);
const REDIRECTS: usize = 4;

/// Why a calendar server did not do it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The address may not be asked, or is none.
    Address(&'static str),
    /// It does not answer, or not now.
    Away,
    /// It does not take the sign-in (any more).
    SignIn,
    /// It is there, but the person may not do this.
    Denied,
    /// The event is not there (any more).
    Gone,
    /// The event is there already, or is not as it was read.
    Changed,
    /// Its answer is not what a calendar server says.
    Strange(&'static str),
}

impl Trouble {
    pub fn text(&self) -> &'static str {
        match self {
            Trouble::Address(why) | Trouble::Strange(why) => why,
            Trouble::Away => "the calendar's server does not answer: try again later",
            Trouble::SignIn => "the calendar's server does not take the sign-in: connect the account again",
            Trouble::Denied => "the calendar's server does not allow this",
            Trouble::Gone => "the event is not in the calendar any more",
            Trouble::Changed => "the event changed in the calendar since it was read",
        }
    }
}

pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    /// Where it came from in the end.
    pub url: Url,
}

impl Answer {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }

    /// Itself, if the server did it.
    pub fn done(self) -> Result<Answer, Trouble> {
        match self.status {
            200..=299 => Ok(self),
            401 => Err(Trouble::SignIn),
            403 | 405 | 423 => Err(Trouble::Denied),
            404 | 410 => Err(Trouble::Gone),
            409 | 412 => Err(Trouble::Changed),
            429 | 500..=599 => Err(Trouble::Away),
            _ => Err(Trouble::Strange("the calendar's server did not understand")),
        }
    }
}

/// `private`: addresses of the hub's own network and plain http are fine too (a hub at home beside its Nextcloud).
#[derive(Clone, Copy, Debug)]
pub struct Web {
    pub private: bool,
}

impl Web {
    /// An address as a person gives it: `https://` may be left out, and feeds come as `webcal://`.
    pub fn address(&self, text: &str) -> Result<Url, Trouble> {
        let text = text.trim();
        let wrong = Trouble::Address("not a web address");
        if text.is_empty() || text.len() > 2000 {
            return Err(wrong);
        }
        let text = match text.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("webcal") => format!("https://{rest}"),
            Some(_) => text.to_string(),
            None => format!("https://{text}"),
        };
        let url = Url::parse(&text).map_err(|_| wrong)?;
        self.allowed(&url)?;
        Ok(url)
    }

    fn allowed(&self, url: &Url) -> Result<(), Trouble> {
        if !(url.scheme() == "https" || self.private && url.scheme() == "http") {
            return Err(Trouble::Address("the address must start with https://"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Trouble::Address("the address must not have a password in it"));
        }
        if url.host_str().is_none() {
            return Err(Trouble::Address("not a web address"));
        }
        Ok(())
    }

    pub async fn send(
        &self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: impl Into<Vec<u8>>,
    ) -> Result<Answer, Trouble> {
        let body: Vec<u8> = body.into();
        let work = async {
            let mut url = url.clone();
            for _ in 0..=REDIRECTS {
                let answer = self.once(method, &url, headers, body.clone()).await?;
                if !matches!(answer.status, 301 | 302 | 303 | 307 | 308) {
                    return Ok(answer);
                }
                let next = url.join(answer.header("location"));
                let next = next.map_err(|_| Trouble::Strange("the calendar's server sends the hub nowhere"))?;
                if url.scheme() == "https" && next.scheme() != "https" {
                    return Err(Trouble::Address("the address must start with https://"));
                }
                url = next;
            }
            Err(Trouble::Strange("the calendar's server sends the hub around"))
        };
        tokio::time::timeout(TIMEOUT, work).await.unwrap_or(Err(Trouble::Away))
    }

    async fn once(&self, method: &str, url: &Url, headers: &[(&str, &str)], body: Vec<u8>) -> Result<Answer, Trouble> {
        self.allowed(url)?;
        let host = url.host_str().unwrap_or_default().to_string();
        let name = host.trim_start_matches('[').trim_end_matches(']').to_string();
        let port = url.port_or_known_default().unwrap_or(443);
        let found: Vec<_> = tokio::net::lookup_host((name.as_str(), port))
            .await
            .map_err(|_| Trouble::Address("there is no such server"))?
            .collect();
        if !self.private && found.iter().any(|at| !crate::api::is_public(at.ip())) {
            return Err(Trouble::Address("the server is not on the public internet"));
        }
        // The very address that was looked at: the name is not asked for again.
        let mut tcp = Err(Trouble::Away);
        for at in &found {
            if let Ok(stream) = TcpStream::connect(at).await {
                tcp = Ok(stream);
                break;
            }
        }
        let tcp = tcp?;
        let mut sender = if url.scheme() == "https" {
            let name = ServerName::try_from(name).map_err(|_| Trouble::Address("there is no such server"))?;
            let tls = crate::api::tls_connector().connect(name, tcp).await;
            let tls = tls.map_err(|_| Trouble::Strange("the calendar's server has no valid certificate"))?;
            let (sender, connection) = handshake(TokioIo::new(tls)).await?;
            tokio::spawn(connection);
            sender
        } else {
            let (sender, connection) = handshake(TokioIo::new(tcp)).await?;
            tokio::spawn(connection);
            sender
        };
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };
        let shown = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
        let mut request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, shown)
            .header(header::USER_AGENT, concat!("ondaero-hub/", env!("CARGO_PKG_VERSION")));
        for (key, value) in headers {
            let mut value =
                HeaderValue::from_str(value).map_err(|_| Trouble::Address("a character that cannot be sent"))?;
            value.set_sensitive(key.eq_ignore_ascii_case("authorization"));
            request = request.header(*key, value);
        }
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| Trouble::Address("not a web address"))?;
        let response = sender.send_request(request).await.map_err(|_| Trouble::Away)?;
        let (head, body) = response.into_parts();
        let body = Limited::new(body, LIMIT)
            .collect()
            .await
            .map_err(|_| Trouble::Strange("the calendar is too big"))?
            .to_bytes();
        Ok(Answer {
            status: head.status.as_u16(),
            headers: head.headers,
            body: body.to_vec(),
            url: url.clone(),
        })
    }
}

type Sender = hyper::client::conn::http1::SendRequest<Full<Bytes>>;

async fn handshake<I>(io: I) -> Result<(Sender, impl Future<Output = hyper::Result<()>>), Trouble>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|_| Trouble::Away)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_cloud_hub_asks_only_public_addresses() {
        let web = Web { private: false };
        assert_eq!(
            web.address("webcal://example.test/a.ics").unwrap().as_str(),
            "https://example.test/a.ics"
        );
        assert_eq!(web.address("example.test").unwrap().as_str(), "https://example.test/");
        for wrong in [
            "http://example.test/",
            "ftp://example.test/",
            "https://me:pass@example.test/",
            "",
            "https://",
        ] {
            assert!(web.address(wrong).is_err(), "{wrong}");
        }
        for inside in [
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://10.0.0.1:8443/",
            "https://169.254.169.254/",
        ] {
            let url = web.address(inside).unwrap();
            let answer = web.send("GET", &url, &[], Vec::new()).await.map(|answer| answer.status);
            assert_eq!(
                answer,
                Err(Trouble::Address("the server is not on the public internet")),
                "{inside}"
            );
        }
    }
}
