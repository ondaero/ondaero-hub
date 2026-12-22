// SPDX-License-Identifier: GPL-3.0-or-later
//! Google Calendar API v3, with an OAuth client the hub's operator registers (`ONDAERO_HUB_GOOGLE_CLIENT_ID`). The hub
//! keeps the refresh token; Google repeats the events and sends the invitations.

use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde_json::{Value, json};
use url::Url;

use super::web::{Answer, Trouble, Web};
use super::{Draft, Event, Found, Remote, ics};

/// The calendars' names, and their events.
const SCOPES: &str = "https://www.googleapis.com/auth/calendar.calendarlist.readonly \
                      https://www.googleapis.com/auth/calendar.events";
const PAGES: usize = 20;
const STRANGE: Trouble = Trouble::Strange("Google's answer is not what it was");

impl std::fmt::Debug for App {
    /// Without its secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct App {
    pub client_id: String,
    pub client_secret: String,
    /// The app's page Google sends the person back to.
    pub redirect: String,
    pub sign_in: String,
    pub token: String,
    pub api: String,
}

impl App {
    pub fn new(client_id: &str, client_secret: &str, redirect: &str) -> App {
        App {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            redirect: redirect.into(),
            sign_in: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            api: "https://www.googleapis.com/calendar/v3".into(),
        }
    }

    /// Where the person says yes. `consent` makes Google give a refresh token each time.
    pub fn ask(&self, state: &str, challenge: &str) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        for (key, value) in [
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", &self.redirect),
            ("response_type", "code"),
            ("scope", SCOPES),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", state),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ] {
            query.append_pair(key, value);
        }
        format!("{}?{}", self.sign_in, query.finish())
    }

    async fn tokens(&self, web: &Web, pairs: &[(&str, &str)]) -> Result<Value, Trouble> {
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("client_secret", &self.client_secret)
            .extend_pairs(pairs)
            .finish();
        let url = Url::parse(&self.token).map_err(|_| STRANGE)?;
        let headers = [("Content-Type", "application/x-www-form-urlencoded")];
        let answer = web.send("POST", &url, &headers, form).await?;
        match answer.status {
            200 => serde_json::from_slice(&answer.body).map_err(|_| STRANGE),
            // `invalid_grant`: the person took it back, or it ran out.
            400 | 401 => Err(Trouble::SignIn),
            _ => Err(Trouble::Away),
        }
    }

    /// The refresh token for the code the person came back with.
    pub async fn redeem(&self, web: &Web, code: &str, verifier: &str) -> Result<String, Trouble> {
        let answer = self
            .tokens(
                web,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", verifier),
                    ("redirect_uri", &self.redirect),
                ],
            )
            .await?;
        let given = answer["scope"].as_str().unwrap_or_default();
        if !SCOPES
            .split(' ')
            .all(|scope| given.split(' ').any(|have| have == scope))
        {
            return Err(Trouble::Address(
                "Google was not allowed to show and change the calendars: try again",
            ));
        }
        answer["refresh_token"].as_str().map(str::to_string).ok_or(STRANGE)
    }

    /// An access token and until when it works.
    pub async fn access(&self, web: &Web, refresh: &str) -> Result<(String, Instant), Trouble> {
        let answer = self
            .tokens(web, &[("grant_type", "refresh_token"), ("refresh_token", refresh)])
            .await?;
        let token = answer["access_token"].as_str().ok_or(STRANGE)?.to_string();
        let lasts = answer["expires_in"].as_u64().unwrap_or(600).clamp(60, 7200);
        Ok((token, Instant::now() + Duration::from_secs(lasts - 30)))
    }
}

pub struct Google<'a> {
    pub web: &'a Web,
    pub api: &'a str,
    pub token: &'a str,
}

fn moment(side: &Value) -> Option<(bool, i64)> {
    if let Some(day) = side["date"].as_str() {
        let day: jiff::civil::Date = day.parse().ok()?;
        return Some((true, ics::ms_in(day.at(0, 0, 0, 0), "UTC")?));
    }
    let at: Timestamp = side["dateTime"].as_str()?.parse().ok()?;
    Some((false, at.as_millisecond()))
}

fn event(value: &Value, zone: &str) -> Option<Event> {
    if value["status"] == "cancelled" {
        return None;
    }
    let (all_day, start_ms) = moment(&value["start"])?;
    let (_, end_ms) = moment(&value["end"])?;
    let text = |key: &str| value[key].as_str().unwrap_or_default().trim().to_string();
    let people = value["attendees"].as_array().cloned().unwrap_or_default();
    let declined = people
        .iter()
        .any(|person| person["self"] == true && person["responseStatus"] == "declined");
    let attendees = people
        .iter()
        .filter_map(|person| {
            let status = match person["responseStatus"].as_str() {
                Some("needsAction") | None => "waiting",
                Some(word) => word,
            };
            Some(json!({"email": person["email"].as_str()?.to_lowercase(),
                        "name": person["displayName"].as_str().unwrap_or_default(), "status": status}))
        })
        .take(super::PEOPLE_MAX)
        .collect();
    Some(Event {
        remote: value["id"].as_str()?.to_string(),
        instance: String::new(),
        etag: text("etag"),
        title: text("summary"),
        description: text("description"),
        location: text("location"),
        all_day,
        start_ms,
        end_ms: end_ms.max(start_ms),
        time_zone: (!all_day).then(|| value["start"]["timeZone"].as_str().unwrap_or(zone).to_string()),
        attendees,
        organizer: value["organizer"]["email"].as_str().map(str::to_lowercase),
        mine: value["organizer"].is_null() || value["organizer"]["self"] == true,
        busy: !declined && value["transparency"] != "transparent",
        recurring: value["recurringEventId"].is_string(),
        private: matches!(value["visibility"].as_str(), Some("private" | "confidential")),
    })
}

/// The event as Google takes it. `known`: its people as Google has them, with their answers.
fn body(draft: &Draft, known: &Value) -> Value {
    let side = |ms: i64| {
        if draft.all_day {
            let day = ics::local_in(ms, "UTC").map(|at| at.date().to_string());
            return json!({"date": day, "dateTime": null, "timeZone": null});
        }
        let at = Timestamp::from_millisecond(ms).map(|at| at.to_string()).ok();
        json!({"date": null, "dateTime": at, "timeZone": draft.time_zone})
    };
    let people: Vec<Value> = draft
        .attendees
        .iter()
        .map(|mail| {
            let kept = known.as_array().into_iter().flatten().find(|person| {
                person["email"]
                    .as_str()
                    .is_some_and(|known| known.eq_ignore_ascii_case(mail))
            });
            kept.cloned().unwrap_or_else(|| json!({"email": mail}))
        })
        .collect();
    json!({"summary": draft.title, "description": draft.description, "location": draft.location,
           "start": side(draft.start_ms), "end": side(draft.end_ms), "attendees": people})
}

fn told(invite: bool) -> (&'static str, &'static str) {
    ("sendUpdates", if invite { "all" } else { "none" })
}

impl Google<'_> {
    fn url(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Url, Trouble> {
        let mut url = Url::parse(self.api).map_err(|_| STRANGE)?;
        url.path_segments_mut().map_err(|()| STRANGE)?.extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    async fn ask(&self, method: &str, url: &Url, etag: Option<(&str, &str)>, body: Value) -> Result<Answer, Trouble> {
        let authorization = format!("Bearer {}", self.token);
        let mut headers = vec![
            ("Authorization", authorization.as_str()),
            ("Accept", "application/json"),
        ];
        headers.extend(etag);
        let body = if body.is_null() {
            Vec::new()
        } else {
            headers.push(("Content-Type", "application/json"));
            body.to_string().into_bytes()
        };
        self.web.send(method, url, &headers, body).await
    }

    async fn json(&self, url: &Url) -> Result<Value, Trouble> {
        let answer = self.ask("GET", url, None, Value::Null).await?.done()?;
        serde_json::from_slice(&answer.body).map_err(|_| STRANGE)
    }

    pub async fn calendars(&self) -> Result<Found, Trouble> {
        let url = self.url(&["users", "me", "calendarList"], &[("maxResults", "100")])?;
        let found = self.json(&url).await?;
        let items = found["items"].as_array().ok_or(STRANGE)?;
        let main = items.iter().find(|item| item["primary"] == true);
        let address = main
            .and_then(|item| item["id"].as_str())
            .unwrap_or("Google")
            .to_lowercase();
        Ok(Found {
            emails: vec![address.clone()],
            address,
            invites: true,
            calendars: items
                .iter()
                .filter_map(|item| {
                    let name = item["summaryOverride"].as_str().or(item["summary"].as_str());
                    Some(Remote {
                        remote: item["id"].as_str()?.to_string(),
                        name: name.unwrap_or("Calendar").to_string(),
                        color: item["backgroundColor"].as_str().map(str::to_string),
                        time_zone: item["timeZone"].as_str().map(str::to_string),
                        writable: matches!(item["accessRole"].as_str(), Some("owner" | "writer")),
                    })
                })
                .collect(),
        })
    }

    /// The events of a stretch of time and a mark of them; none if the mark is still `mark`.
    pub async fn pull(
        &self,
        calendar: &str,
        zone: &str,
        window: (i64, i64),
        mark: &str,
    ) -> Result<Option<(Vec<Event>, String)>, Trouble> {
        let edge = |ms: i64| {
            Timestamp::from_millisecond(ms)
                .map(|at| at.to_string())
                .unwrap_or_default()
        };
        let (from, to) = (edge(window.0), edge(window.1));
        let mut page = String::new();
        let (mut events, mut new_mark) = (Vec::new(), String::new());
        for number in 0..PAGES {
            let mut query = vec![
                ("singleEvents", "true"),
                ("maxResults", "1000"),
                ("timeMin", from.as_str()),
                ("timeMax", to.as_str()),
            ];
            if !page.is_empty() {
                query.push(("pageToken", page.as_str()));
            }
            let url = self.url(&["calendars", calendar, "events"], &query)?;
            let same = (number == 0 && !mark.is_empty()).then_some(("If-None-Match", mark));
            let answer = self.ask("GET", &url, same, Value::Null).await?;
            if answer.status == 304 {
                return Ok(None);
            }
            let answer = answer.done()?;
            let found: Value = serde_json::from_slice(&answer.body).map_err(|_| STRANGE)?;
            let items = found["items"].as_array().ok_or(STRANGE)?;
            events.extend(items.iter().filter_map(|item| event(item, zone)));
            match found["nextPageToken"].as_str() {
                Some(next) => page = next.to_string(),
                None => {
                    // A mark of the first page says nothing of the others.
                    if number == 0 {
                        new_mark = found["etag"].as_str().unwrap_or_default().to_string();
                    }
                    break;
                }
            }
        }
        Ok(Some((events, new_mark)))
    }

    async fn raw(&self, calendar: &str, id: &str) -> Result<Value, Trouble> {
        self.json(&self.url(&["calendars", calendar, "events", id], &[])?).await
    }

    pub async fn get(&self, calendar: &str, id: &str, zone: &str) -> Result<Event, Trouble> {
        event(&self.raw(calendar, id).await?, zone).ok_or(Trouble::Gone)
    }

    pub async fn create(&self, calendar: &str, id: &str, draft: &Draft, invite: bool) -> Result<(), Trouble> {
        let mut new = body(draft, &Value::Null);
        new["id"] = json!(id);
        let url = self.url(&["calendars", calendar, "events"], &[told(invite)])?;
        self.ask("POST", &url, None, new).await?.done()?;
        Ok(())
    }

    pub async fn update(&self, calendar: &str, event: &Event, draft: &Draft, invite: bool) -> Result<(), Trouble> {
        let now = self.raw(calendar, &event.remote).await?;
        let url = self.url(&["calendars", calendar, "events", &event.remote], &[told(invite)])?;
        let body = body(draft, &now["attendees"]);
        self.ask("PATCH", &url, Some(("If-Match", &event.etag)), body)
            .await?
            .done()?;
        Ok(())
    }

    pub async fn delete(&self, calendar: &str, event: &Event, invite: bool) -> Result<(), Trouble> {
        let url = self.url(&["calendars", calendar, "events", &event.remote], &[told(invite)])?;
        self.ask("DELETE", &url, Some(("If-Match", &event.etag)), Value::Null)
            .await?
            .done()?;
        Ok(())
    }
}
