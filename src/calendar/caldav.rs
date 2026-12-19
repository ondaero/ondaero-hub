// SPDX-License-Identifier: GPL-3.0-or-later
//! CalDAV (RFC 4791; iCloud, Fastmail, Nextcloud, mailbox.org …): the calendars of an account, the events of a stretch
//! of time, and single events written back under their ETag. Invitations are the server's to send (RFC 6638).

use base64::Engine;
use jiff::Timestamp;
use url::Url;

use super::web::{Answer, Trouble, Web};
use super::{Event, Found, Remote, ics};

const STRANGE: Trouble = Trouble::Strange("this is no CalDAV server, or not its address");
const CALENDARS_MAX: usize = 100;

pub struct Dav<'a> {
    pub web: &'a Web,
    pub username: &'a str,
    pub password: &'a str,
}

/// One `response` of a multistatus: its address and the properties that were found.
struct Item {
    href: String,
    xml: String,
}

fn local<'a>(node: roxmltree::Node<'a, 'a>, name: &'a str) -> impl Iterator<Item = roxmltree::Node<'a, 'a>> {
    node.descendants()
        .filter(move |node| node.is_element() && node.tag_name().name() == name)
}

/// The items of an answer, each with the text of its own properties as a document of its own.
fn items(answer: &Answer) -> Result<Vec<Item>, Trouble> {
    if answer.status != 207 {
        return Err(STRANGE);
    }
    let text = answer.text();
    let document = roxmltree::Document::parse(&text).map_err(|_| STRANGE)?;
    Ok(local(document.root(), "response")
        .filter_map(|response| {
            let href = local(response, "href").next()?.text()?.trim().to_string();
            let mut xml = String::from("<item>");
            for stat in local(response, "propstat") {
                let fine = local(stat, "status").next().and_then(|node| node.text());
                if fine.is_none_or(|status| status.contains(" 200")) {
                    for prop in local(stat, "prop") {
                        copy(prop, &mut xml);
                    }
                }
            }
            xml.push_str("</item>");
            Some(Item { href, xml })
        })
        .collect())
}

/// A node written again without its namespaces: what follows asks only for names.
fn copy(node: roxmltree::Node, out: &mut String) {
    if let Some(text) = node.text().filter(|_| node.is_text()) {
        for c in text.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '\r' => out.push_str("&#13;"),
                c => out.push(c),
            }
        }
    }
    if !node.is_element() {
        return;
    }
    let name = node.tag_name().name();
    out.push_str(&format!("<{name}"));
    if let Some(value) = node.attribute("name") {
        let value: String = value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        out.push_str(&format!(" name=\"{value}\""));
    }
    out.push('>');
    node.children().for_each(|child| copy(child, out));
    out.push_str(&format!("</{name}>"));
}

impl Item {
    /// Reads its properties.
    fn read<T>(&self, work: impl FnOnce(roxmltree::Node) -> T) -> Option<T> {
        let document = roxmltree::Document::parse(&self.xml).ok()?;
        Some(work(document.root_element()))
    }

    fn text(&self, name: &str) -> Option<String> {
        self.read(|item| {
            let text = local(item, name).next()?.text()?.to_string();
            (!text.trim().is_empty()).then_some(text)
        })?
    }

    fn inner_href(&self, name: &str) -> Option<String> {
        self.read(|item| {
            let found = local(item, name).next()?;
            Some(local(found, "href").next()?.text()?.trim().to_string())
        })?
    }
}

fn same_server(a: &Url, b: &Url) -> bool {
    (a.scheme(), a.host_str(), a.port_or_known_default()) == (b.scheme(), b.host_str(), b.port_or_known_default())
}

impl Dav<'_> {
    async fn ask(
        &self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: impl Into<Vec<u8>>,
    ) -> Result<Answer, Trouble> {
        let pair = format!("{}:{}", self.username, self.password);
        let authorization = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair));
        let mut all = vec![("Authorization", authorization.as_str())];
        all.extend_from_slice(headers);
        self.web.send(method, url, &all, body).await
    }

    async fn find(&self, url: &Url, depth: &str, props: &str) -> Result<Answer, Trouble> {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:propfind xmlns:d=\"DAV:\" \
             xmlns:c=\"urn:ietf:params:xml:ns:caldav\" xmlns:s=\"http://calendarserver.org/ns/\" \
             xmlns:a=\"http://apple.com/ns/ical/\"><d:prop>{props}</d:prop></d:propfind>"
        );
        let headers = [("Depth", depth), ("Content-Type", "application/xml; charset=utf-8")];
        self.ask("PROPFIND", url, &headers, body).await?.done()
    }

    /// The account's calendars, from any address of the server (its own, or just its host).
    pub async fn connect(&self, address: &Url) -> Result<Found, Trouble> {
        let mut known = None;
        let mut why = STRANGE;
        let well_known = address.join("/.well-known/caldav").map_err(|_| STRANGE)?;
        for url in [address, &well_known] {
            match self.find(url, "0", "<d:current-user-principal/>").await {
                Ok(answer) => {
                    let found = items(&answer).ok().and_then(|items| {
                        let found = items.iter().find_map(|item| item.inner_href("current-user-principal"));
                        found.and_then(|href| answer.url.join(&href).ok())
                    });
                    if found.is_some() {
                        known = found;
                        break;
                    }
                }
                Err(trouble @ (Trouble::SignIn | Trouble::Address(_))) => return Err(trouble),
                Err(Trouble::Away) => why = Trouble::Away,
                Err(_) => {}
            }
        }
        let principal = known.ok_or(why)?;
        let answer = self
            .find(&principal, "0", "<c:calendar-home-set/><c:calendar-user-address-set/>")
            .await?;
        let found = items(&answer)?;
        let home = found.iter().find_map(|item| item.inner_href("calendar-home-set"));
        let home = answer.url.join(&home.ok_or(STRANGE)?).map_err(|_| STRANGE)?;
        let mut emails: Vec<String> = found
            .iter()
            .filter_map(|item| {
                item.read(|item| {
                    let set = local(item, "calendar-user-address-set").next();
                    let set = set.into_iter().flat_map(|set| local(set, "href"));
                    let mails =
                        set.filter_map(|href| href.text()?.trim().strip_prefix("mailto:").map(str::to_lowercase));
                    mails.collect::<Vec<_>>()
                })
            })
            .flatten()
            .filter(|mail| mail.contains('@'))
            .collect();
        if emails.is_empty() && self.username.contains('@') {
            emails.push(self.username.to_lowercase());
        }
        let (calendars, invites) = self.calendars(&home).await?;
        Ok(Found {
            address: home.to_string(),
            emails,
            invites,
            calendars,
        })
    }

    /// The calendars in `home`, and whether the server tells the people of an event itself.
    pub async fn calendars(&self, home: &Url) -> Result<(Vec<Remote>, bool), Trouble> {
        let answer = self
            .find(
                home,
                "1",
                "<d:resourcetype/><d:displayname/><a:calendar-color/><c:calendar-timezone/>\
                 <c:supported-calendar-component-set/><d:current-user-privilege-set/>",
            )
            .await?;
        let mut out = Vec::new();
        for item in items(&answer)? {
            let is = item.read(|node| {
                let kind = local(node, "resourcetype").next();
                let calendar = kind.is_some_and(|kind| local(kind, "calendar").next().is_some());
                let parts: Vec<_> = local(node, "comp").filter_map(|comp| comp.attribute("name")).collect();
                let events = parts.is_empty() || parts.contains(&"VEVENT");
                let rights = local(node, "current-user-privilege-set").next();
                let writes = rights.is_none_or(|rights| {
                    ["all", "write", "write-content"]
                        .iter()
                        .any(|name| local(rights, name).next().is_some())
                });
                (calendar && events, writes)
            });
            let Some((true, writable)) = is else { continue };
            let Ok(url) = answer.url.join(&item.href) else { continue };
            // Its password goes to no other server than the one that has the account.
            if !same_server(&url, &answer.url) || out.len() >= CALENDARS_MAX {
                continue;
            }
            let zone = item.text("calendar-timezone").and_then(|text| ics::zone_in(&text));
            out.push(Remote {
                name: item.text("displayname").unwrap_or_else(|| "Calendar".into()),
                color: item.text("calendar-color"),
                time_zone: zone,
                writable,
                remote: url.to_string(),
            });
        }
        let options = self.ask("OPTIONS", home, &[], Vec::new()).await;
        let invites = options.is_ok_and(|answer| {
            let dav = answer.headers.get_all("dav").iter();
            dav.filter_map(|value| value.to_str().ok())
                .any(|value| value.split(',').any(|part| part.trim() == "calendar-auto-schedule"))
        });
        Ok((out, invites))
    }

    /// What changes when the calendar does; empty if the server has no such mark.
    pub async fn mark(&self, calendar: &Url) -> Result<String, Trouble> {
        let answer = self.find(calendar, "0", "<s:getctag/><d:sync-token/>").await?;
        let items = items(&answer)?;
        let marks = items
            .iter()
            .find_map(|item| item.text("getctag").or(item.text("sync-token")));
        Ok(marks.unwrap_or_default())
    }

    pub async fn pull(
        &self,
        calendar: &Url,
        me: &[String],
        zone: &str,
        window: (i64, i64),
    ) -> Result<Vec<Event>, Trouble> {
        let edge = |ms: i64| {
            let at = Timestamp::from_millisecond(ms).unwrap_or(Timestamp::UNIX_EPOCH);
            at.strftime("%Y%m%dT%H%M%SZ").to_string()
        };
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><c:calendar-query xmlns:d=\"DAV:\" \
             xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter>\
             <c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\"><c:time-range start=\"{}\" end=\"{}\"/>\
             </c:comp-filter></c:comp-filter></c:filter></c:calendar-query>",
            edge(window.0),
            edge(window.1)
        );
        let headers = [("Depth", "1"), ("Content-Type", "application/xml; charset=utf-8")];
        let answer = self.ask("REPORT", calendar, &headers, body).await?.done()?;
        let mut out = Vec::new();
        for item in items(&answer)? {
            let (Some(text), Ok(url)) = (item.text("calendar-data"), answer.url.join(&item.href)) else {
                continue;
            };
            if !same_server(&url, calendar) {
                continue;
            }
            let etag = item.text("getetag").unwrap_or_default();
            // One the hub cannot read is left out, not the calendar.
            if let Ok(events) = ics::events(&text, url.as_str(), etag.trim(), me, zone, window) {
                out.extend(events);
            }
        }
        Ok(out)
    }

    /// An event's text and its ETag.
    pub async fn get(&self, event: &Url) -> Result<(String, String), Trouble> {
        let answer = self
            .ask("GET", event, &[("Accept", "text/calendar")], Vec::new())
            .await?
            .done()?;
        Ok((answer.text(), answer.header("etag").to_string()))
    }

    /// Writes an event: a new one (`etag` none), or over the one with this ETag.
    pub async fn put(&self, event: &Url, text: &str, etag: Option<&str>) -> Result<(), Trouble> {
        let mark = match etag {
            None => Some(("If-None-Match", "*")),
            Some("") => None,
            Some(etag) => Some(("If-Match", etag)),
        };
        let mut headers = vec![("Content-Type", "text/calendar; charset=utf-8")];
        headers.extend(mark);
        self.ask("PUT", event, &headers, text).await?.done()?;
        Ok(())
    }

    pub async fn delete(&self, event: &Url, etag: &str) -> Result<(), Trouble> {
        let headers = [("If-Match", etag)];
        let headers = if etag.is_empty() { &[][..] } else { &headers[..] };
        self.ask("DELETE", event, headers, Vec::new()).await?.done()?;
        Ok(())
    }
}
