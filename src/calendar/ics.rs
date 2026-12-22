// SPDX-License-Identifier: GPL-3.0-or-later
//! iCalendar (RFC 5545): what a calendar server or a feed gives as the events of a stretch of time, and an event as
//! it is written back. What the hub does not know stays in a text it changes.

use std::collections::HashMap;

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use super::{Draft, Event};

/// Occurrences taken of one event and of one calendar: a runaway rule does not fill the database.
const OCCURRENCES: u16 = 1000;
const EVENTS: usize = 5000;
const DAY_MS: i64 = 24 * 3600 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct Prop {
    name: String,
    params: Vec<(String, String)>,
    /// As written: text is still escaped.
    value: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Part {
    name: String,
    props: Vec<Prop>,
    parts: Vec<Part>,
}

impl Prop {
    fn new(name: &str, value: impl Into<String>) -> Prop {
        Prop {
            name: name.into(),
            params: Vec::new(),
            value: value.into(),
        }
    }

    fn param(&self, name: &str) -> Option<&str> {
        let found = self.params.iter().find(|(key, _)| key.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.as_str())
    }

    fn set_param(&mut self, name: &str, value: Option<&str>) {
        self.params.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
        if let Some(value) = value {
            self.params.push((name.into(), value.into()));
        }
    }

    fn mail(&self) -> Option<String> {
        let value = self.value.trim();
        let mail = value.get(..7).filter(|head| head.eq_ignore_ascii_case("mailto:"));
        let mail = mail.and_then(|_| value.get(7..)).or(self.param("EMAIL"))?;
        Some(mail.trim().to_lowercase()).filter(|mail| mail.contains('@'))
    }
}

impl Part {
    fn new(name: &str) -> Part {
        Part {
            name: name.into(),
            ..Part::default()
        }
    }

    fn get(&self, name: &str) -> Option<&Prop> {
        self.props.iter().find(|prop| prop.name == name)
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Prop> {
        self.props.iter().filter(move |prop| prop.name == name)
    }

    fn text(&self, name: &str) -> String {
        self.get(name).map(|prop| plain(&prop.value)).unwrap_or_default()
    }

    /// Puts `prop` where the first of its name is; `None` takes them all away.
    fn set(&mut self, name: &str, prop: Option<Prop>) {
        let at = self.props.iter().position(|kept| kept.name == name);
        self.props.retain(|kept| kept.name != name);
        if let Some(prop) = prop {
            let at = at.unwrap_or(self.props.len()).min(self.props.len());
            self.props.insert(at, prop);
        }
    }

    fn set_text(&mut self, name: &str, text: &str) {
        self.set(name, (!text.is_empty()).then(|| Prop::new(name, escaped(text))));
    }

    fn write(&self, out: &mut String) {
        line(out, &format!("BEGIN:{}", self.name));
        for prop in &self.props {
            let mut text = prop.name.clone();
            for (key, value) in &prop.params {
                let value: String = value.chars().filter(|c| *c != '"' && !c.is_control()).collect();
                let quoted = value.contains([':', ';', ',']);
                let mark = if quoted { "\"" } else { "" };
                text.push_str(&format!(";{key}={mark}{value}{mark}"));
            }
            text.push(':');
            text.push_str(&prop.value);
            line(out, &text);
        }
        for part in &self.parts {
            part.write(out);
        }
        line(out, &format!("END:{}", self.name));
    }
}

impl std::fmt::Display for Part {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = String::new();
        self.write(&mut out);
        f.write_str(&out)
    }
}

/// One content line, folded at 75 bytes.
fn line(out: &mut String, text: &str) {
    let mut width = 0;
    for c in text.chars().filter(|c| !matches!(c, '\r' | '\n' | '\0')) {
        if width + c.len_utf8() > 74 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(c);
        width += c.len_utf8();
    }
    out.push_str("\r\n");
}

fn plain(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(next) => out.push(next),
                None => {}
            },
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace('\n', "\\n")
}

/// The calendar in `text`.
pub fn parse(text: &str) -> Result<Part, String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.trim_start_matches('\u{feff}').split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        match (raw.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => lines.push(raw.to_string()),
        }
    }
    let mut open: Vec<Part> = Vec::new();
    for text in lines.iter().filter(|line| !line.trim().is_empty()) {
        // A line that is none is left out, not the whole calendar.
        let Some(prop) = prop(text) else { continue };
        match prop.name.as_str() {
            "BEGIN" if open.len() < 8 => open.push(Part::new(&prop.value.trim().to_uppercase())),
            "BEGIN" => return Err("not a calendar".into()),
            "END" => {
                let part = open.pop().ok_or("not a calendar")?;
                match open.last_mut() {
                    Some(parent) => parent.parts.push(part),
                    None if part.name == "VCALENDAR" => return Ok(part),
                    None => return Err("not a calendar".into()),
                }
            }
            _ => open.last_mut().ok_or("not a calendar")?.props.push(prop),
        }
    }
    Err("not a calendar".into())
}

fn prop(text: &str) -> Option<Prop> {
    let mut quoted = false;
    let mut cuts = Vec::new();
    let mut end = None;
    for (at, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => cuts.push(at),
            ':' if !quoted => {
                end = Some(at);
                break;
            }
            _ => {}
        }
    }
    let end = end?;
    cuts.push(end);
    let name = text[..cuts[0]].trim().to_uppercase();
    let params = cuts.windows(2).filter_map(|cut| {
        let (key, value) = text[cut[0] + 1..cut[1]].split_once('=')?;
        Some((key.trim().to_uppercase(), value.replace('"', "")))
    });
    (!name.is_empty()).then(|| Prop {
        params: params.collect(),
        name,
        value: text[end + 1..].to_string(),
    })
}

// Time

/// Outlook's names of the more common zones; the rest are known by `X-LIC-LOCATION`, or read as the calendar's own.
const WINDOWS_ZONES: [(&str, &str); 36] = [
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("GMT Standard Time", "Europe/London"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("FLE Standard Time", "Europe/Kyiv"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("Belarus Standard Time", "Europe/Minsk"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("Georgian Standard Time", "Asia/Tbilisi"),
    ("Central Asia Standard Time", "Asia/Almaty"),
    ("India Standard Time", "Asia/Kolkata"),
    ("SE Asia Standard Time", "Asia/Bangkok"),
    ("China Standard Time", "Asia/Shanghai"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("E. Australia Standard Time", "Australia/Brisbane"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("Eastern Standard Time", "America/New_York"),
    ("Central Standard Time", "America/Chicago"),
    ("Mountain Standard Time", "America/Denver"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
    ("Argentina Standard Time", "America/Buenos_Aires"),
    ("South Africa Standard Time", "Africa/Johannesburg"),
];

fn known_zone(name: &str) -> Option<String> {
    let name = name.trim();
    if name.len() <= 64 && TimeZone::get(name).is_ok() {
        return Some(name.to_string());
    }
    // `/mozilla.org/20050126_1/Europe/Berlin`
    let parts: Vec<&str> = name.rsplitn(3, '/').collect();
    if let [city, area, _] = parts[..]
        && TimeZone::get(&format!("{area}/{city}")).is_ok()
    {
        return Some(format!("{area}/{city}"));
    }
    let found = WINDOWS_ZONES.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
    found.map(|(_, zone)| zone.to_string())
}

/// What the zones of one calendar's text are called here.
struct Zones {
    own: HashMap<String, String>,
    /// For times with no zone, and zones nobody knows.
    other: String,
}

impl Zones {
    fn of(calendar: &Part, other: &str) -> Zones {
        let mut own = HashMap::new();
        for part in calendar.parts.iter().filter(|part| part.name == "VTIMEZONE") {
            let id = part.text("TZID");
            let zone = known_zone(&id).or_else(|| known_zone(&part.text("X-LIC-LOCATION")));
            if let Some(zone) = zone {
                own.insert(id, zone);
            }
        }
        let said = calendar.get("X-WR-TIMEZONE").and_then(|prop| known_zone(&prop.value));
        Zones {
            own,
            other: said.unwrap_or_else(|| other.to_string()),
        }
    }

    fn name(&self, id: Option<&str>) -> String {
        id.and_then(|id| self.own.get(id).cloned().or_else(|| known_zone(id)))
            .unwrap_or_else(|| self.other.clone())
    }
}

/// When something is: a day, or a time in a zone.
#[derive(Clone, Debug)]
struct When {
    all_day: bool,
    local: DateTime,
    zone: String,
}

impl When {
    /// A day counts from midnight UTC (`Event::start_ms`).
    fn ms(&self) -> Option<i64> {
        let zone = if self.all_day { "UTC" } else { &self.zone };
        ms_in(self.local, zone)
    }
}

pub fn ms_in(local: DateTime, zone: &str) -> Option<i64> {
    let zone = TimeZone::get(zone).ok()?;
    Some(local.to_zoned_datetime(zone).ok()?.timestamp().as_millisecond())
}

pub fn local_in(ms: i64, zone: &str) -> Option<DateTime> {
    let zone = TimeZone::get(zone).ok()?;
    Some(Timestamp::from_millisecond(ms).ok()?.to_zoned_datetime(zone).datetime())
}

fn when(text: &str, prop: &Prop, zones: &Zones) -> Option<When> {
    let text = text.trim();
    if prop.param("VALUE") == Some("DATE") || text.len() == 8 {
        let day: Date = text.get(..8)?.parse().ok()?;
        return Some(When {
            all_day: true,
            local: day.at(0, 0, 0, 0),
            zone: "UTC".into(),
        });
    }
    let (text, utc) = match text.strip_suffix('Z') {
        Some(text) => (text, true),
        None => (text, false),
    };
    Some(When {
        all_day: false,
        local: text.parse().ok()?,
        zone: if utc {
            "UTC".into()
        } else {
            zones.name(prop.param("TZID"))
        },
    })
}

fn start_of(event: &Part, zones: &Zones) -> Option<When> {
    let prop = event.get("DTSTART")?;
    when(&prop.value, prop, zones)
}

/// How long it is, in milliseconds.
fn length(event: &Part, start: &When, zones: &Zones) -> i64 {
    let until = |prop: &Prop| Some(when(&prop.value, prop, zones)?.ms()? - start.ms()?);
    let lasts = |prop: &Prop| {
        let span: jiff::Span = prop.value.trim().parse().ok()?;
        let seconds = span.total((jiff::Unit::Second, jiff::SpanRelativeTo::days_are_24_hours()));
        Some(seconds.ok()? as i64 * 1000)
    };
    let default = if start.all_day { DAY_MS } else { 0 };
    let given = event
        .get("DTEND")
        .and_then(until)
        .or(event.get("DURATION").and_then(lasts));
    let given = given.filter(|ms| (0..=400 * DAY_MS).contains(ms)).unwrap_or(default);
    if start.all_day { given.max(DAY_MS) } else { given }
}

/// The starts of a repeating event in the window. The rule is followed on the wall clock (its times given to the
/// library as if UTC), so nine o'clock stays nine o'clock; then each is a moment in the event's zone.
fn starts(event: &Part, start: &When, zones: &Zones, window: (i64, i64)) -> Result<Vec<i64>, String> {
    let wall = |at: DateTime| at.strftime("%Y%m%dT%H%M%SZ").to_string();
    let same = |when: &When| -> Option<DateTime> {
        if start.all_day || when.all_day || when.zone == start.zone {
            return Some(when.local);
        }
        local_in(when.ms()?, &start.zone)
    };
    let mut text = format!("DTSTART:{}", wall(start.local));
    for rule in event.all("RRULE") {
        let mut kept = Vec::new();
        for item in rule.value.trim().split(';').filter(|item| !item.is_empty()) {
            let (key, value) = item.split_once('=').ok_or("a bad rule")?;
            match key.to_uppercase().as_str() {
                "FREQ" if !matches!(value, "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY") => {
                    return Err("repeats too often".into());
                }
                "UNTIL" => {
                    let mut until = when(value, &Prop::new("UNTIL", ""), zones).ok_or("a bad rule")?;
                    if until.all_day && !start.all_day {
                        // The whole last day.
                        until.local = until.local.date().at(23, 59, 59, 0);
                    }
                    let until = same(&until).ok_or("a bad rule")?;
                    if until < start.local {
                        return Ok(start.ms().into_iter().collect());
                    }
                    kept.push(format!("UNTIL={}", wall(until)));
                }
                key => kept.push(format!("{key}={value}")),
            }
        }
        text.push_str(&format!("\nRRULE:{}", kept.join(";")));
    }
    for name in ["RDATE", "EXDATE"] {
        for prop in event.all(name) {
            for value in prop.value.split(',') {
                // A period (`start/length`) counts by its start.
                let value = value.split('/').next().unwrap_or_default();
                if let Some(at) = when(value, prop, zones).as_ref().and_then(same) {
                    text.push_str(&format!("\n{name}:{}", wall(at)));
                }
            }
        }
    }
    let rules: rrule::RRuleSet = text.parse().map_err(|_| "a rule the hub does not know")?;
    let edge = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|at| at.with_timezone(&rrule::Tz::UTC));
    // A day to each side: the window is in moments, the rule on the wall clock.
    let (from, to) = (
        edge(window.0 - DAY_MS).ok_or("a bad window")?,
        edge(window.1 + DAY_MS).ok_or("a bad window")?,
    );
    let zone = if start.all_day { "UTC" } else { &start.zone };
    let found = rules.after(from).before(to).all(OCCURRENCES).dates;
    Ok(found
        .into_iter()
        .filter_map(|at| ms_in(local_in(at.timestamp_millis(), "UTC")?, zone))
        .collect())
}

// Events

fn people(event: &Part) -> Vec<Value> {
    event
        .all("ATTENDEE")
        .filter_map(|prop| {
            let status = match prop.param("PARTSTAT").map(str::to_uppercase).as_deref() {
                Some("ACCEPTED") => "accepted",
                Some("DECLINED") => "declined",
                Some("TENTATIVE") => "tentative",
                _ => "waiting",
            };
            Some(json!({"email": prop.mail()?, "name": prop.param("CN").unwrap_or_default(), "status": status}))
        })
        .take(super::PEOPLE_MAX)
        .collect()
}

fn cut(text: String, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((at, _)) => text[..at].to_string(),
        None => text,
    }
}

fn event(part: &Part, start: &When, start_ms: i64, length: i64, me: &[String]) -> Event {
    let attendees = people(part);
    let organizer = part.get("ORGANIZER").and_then(Prop::mail);
    let declined = attendees
        .iter()
        .any(|person| person["status"] == "declined" && me.iter().any(|mail| person["email"] == mail.as_str()));
    Event {
        remote: String::new(),
        instance: String::new(),
        etag: String::new(),
        title: cut(part.text("SUMMARY"), super::TITLE_MAX),
        description: cut(part.text("DESCRIPTION"), super::DESCRIPTION_MAX),
        location: cut(part.text("LOCATION"), super::TITLE_MAX),
        all_day: start.all_day,
        start_ms,
        end_ms: start_ms + length,
        time_zone: (!start.all_day).then(|| start.zone.clone()),
        mine: organizer.as_ref().is_none_or(|mail| me.contains(mail)),
        organizer,
        attendees,
        busy: !declined && part.text("TRANSP") != "TRANSPARENT",
        recurring: false,
        private: private(part),
    }
}

/// `CLASS`; a word the hub does not know counts as private (RFC 5545, 3.8.1.3).
fn private(part: &Part) -> bool {
    let class = part.text("CLASS");
    !class.is_empty() && !class.eq_ignore_ascii_case("PUBLIC")
}

fn overlaps(event: &Event, window: (i64, i64)) -> bool {
    event.start_ms < window.1 && event.end_ms >= window.0
}

/// The events of a calendar's text within `window`. `remote` and `etag` say where it came from; for a feed `remote` is
/// empty and each event goes by its UID. `zone` is for times without one; `me`: the addresses of the calendar's person.
pub fn events(
    text: &str,
    remote: &str,
    etag: &str,
    me: &[String],
    zone: &str,
    window: (i64, i64),
) -> Result<Vec<Event>, String> {
    let calendar = parse(text)?;
    let zones = Zones::of(&calendar, zone);
    let mut by_uid: indexmap::IndexMap<String, Vec<&Part>> = indexmap::IndexMap::new();
    for part in calendar.parts.iter().filter(|part| part.name == "VEVENT") {
        by_uid.entry(part.text("UID")).or_default().push(part);
    }
    let mut out = Vec::new();
    for (uid, parts) in by_uid {
        let place = if remote.is_empty() { &uid } else { remote };
        if place.is_empty() || out.len() >= EVENTS {
            continue;
        }
        let mut put = |mut event: Event, instance: String, recurring: bool| {
            if overlaps(&event, window) && out.len() < EVENTS {
                event.remote = place.to_string();
                event.etag = etag.to_string();
                (event.instance, event.recurring) = (instance, recurring);
                out.push(event);
            }
        };
        // A changed occurrence that does not say so itself is as private as its series.
        let series_private = parts
            .iter()
            .any(|part| part.get("RECURRENCE-ID").is_none() && private(part));
        // What was changed of single occurrences, by the moment each was first at.
        let mut changed = HashMap::new();
        for part in &parts {
            if let Some(prop) = part.get("RECURRENCE-ID")
                && let Some(at) = when(&prop.value, prop, &zones).and_then(|when| when.ms())
            {
                changed.insert(at, *part);
            }
        }
        if let Some(master) = parts.iter().find(|part| part.get("RECURRENCE-ID").is_none())
            && master.text("STATUS") != "CANCELLED"
            && let Some(start) = start_of(master, &zones)
            && let Some(start_ms) = start.ms()
        {
            let length = length(master, &start, &zones);
            if master.get("RRULE").is_none() && master.get("RDATE").is_none() {
                put(event(master, &start, start_ms, length, me), String::new(), false);
            } else {
                let window = (window.0 - length, window.1);
                // A rule the hub cannot follow: its first time is shown.
                let starts = starts(master, &start, &zones, window).unwrap_or_else(|_| vec![start_ms]);
                for at in starts {
                    if !changed.contains_key(&at) {
                        put(event(master, &start, at, length, me), at.to_string(), true);
                    }
                }
            }
        }
        for (at, part) in changed {
            if part.text("STATUS") != "CANCELLED"
                && let Some(start) = start_of(part, &zones)
                && let Some(start_ms) = start.ms()
            {
                let length = length(part, &start, &zones);
                let mut event = event(part, &start, start_ms, length, me);
                event.private |= series_private && part.get("CLASS").is_none();
                put(event, at.to_string(), true);
            }
        }
    }
    Ok(out)
}

/// The zone a calendar's description of one is about.
pub fn zone_in(text: &str) -> Option<String> {
    let calendar = parse(text).ok()?;
    let part = calendar.parts.iter().find(|part| part.name == "VTIMEZONE")?;
    known_zone(&part.text("TZID")).or_else(|| known_zone(&part.text("X-LIC-LOCATION")))
}

/// What a feed calls itself.
pub fn name_of(text: &str) -> Result<String, String> {
    let calendar = parse(text)?;
    let name = calendar.text("X-WR-CALNAME");
    Ok(cut(if name.is_empty() { calendar.text("NAME") } else { name }, 100))
}

// Writing

fn now() -> String {
    Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// A time as a property, in `zone` (UTC is written with `Z`).
fn time(name: &str, ms: i64, all_day: bool, zone: &str) -> Option<Prop> {
    let local = local_in(ms, if all_day { "UTC" } else { zone })?;
    if all_day {
        let mut prop = Prop::new(name, local.strftime("%Y%m%d").to_string());
        prop.set_param("VALUE", Some("DATE"));
        return Some(prop);
    }
    let text = local.strftime("%Y%m%dT%H%M%S").to_string();
    if zone == "UTC" {
        return Some(Prop::new(name, format!("{text}Z")));
    }
    let mut prop = Prop::new(name, text);
    prop.set_param("TZID", Some(zone));
    Some(prop)
}

/// The zone's changes of offset around an event, as servers want them beside a `TZID`.
fn zone_part(zone: &str, around: i64) -> Option<Part> {
    let tz = TimeZone::get(zone).ok()?;
    let from = Timestamp::from_millisecond(around - 400 * DAY_MS).ok()?;
    let mut part = Part::new("VTIMEZONE");
    part.props.push(Prop::new("TZID", zone));
    let shown = |offset: jiff::tz::Offset| {
        let seconds = offset.seconds();
        let (sign, seconds) = if seconds < 0 { ('-', -seconds) } else { ('+', seconds) };
        format!("{sign}{:02}{:02}", seconds / 3600, seconds % 3600 / 60)
    };
    let mut before = tz.to_offset_info(from);
    let mut add = |at: DateTime, from: String, to: String, dst: bool| {
        let mut change = Part::new(if dst { "DAYLIGHT" } else { "STANDARD" });
        change.props = vec![
            Prop::new("DTSTART", at.strftime("%Y%m%dT%H%M%S").to_string()),
            Prop::new("TZOFFSETFROM", from),
            Prop::new("TZOFFSETTO", to),
        ];
        part.parts.push(change);
    };
    let first = shown(before.offset());
    add(
        before.offset().to_datetime(from),
        first.clone(),
        first,
        before.dst().is_dst(),
    );
    for change in tz
        .following(from)
        .take_while(|change| change.timestamp().as_millisecond() < around + 400 * DAY_MS)
    {
        let at = before.offset().to_datetime(change.timestamp());
        add(
            at,
            shown(before.offset()),
            shown(change.offset()),
            change.dst().is_dst(),
        );
        before = tz.to_offset_info(change.timestamp());
    }
    Some(part)
}

/// Puts what `draft` says into an event. `invite`: new people are told by the server (RFC 6638), else it is asked not to.
fn fill(part: &mut Part, draft: &Draft, me: Option<&str>, invite: bool, zones: &Zones) -> Option<()> {
    part.set_text("SUMMARY", &draft.title);
    part.set_text("DESCRIPTION", &draft.description);
    part.set_text("LOCATION", &draft.location);
    let start = start_of(part, zones);
    let same = start.as_ref().is_some_and(|start| {
        start.all_day == draft.all_day
            && start.ms() == Some(draft.start_ms)
            && length(part, start, zones) == draft.end_ms - draft.start_ms
            && (draft.all_day || start.zone == draft.time_zone)
    });
    if !same {
        part.set(
            "DTSTART",
            Some(time("DTSTART", draft.start_ms, draft.all_day, &draft.time_zone)?),
        );
        part.set("DURATION", None);
        part.set(
            "DTEND",
            Some(time("DTEND", draft.end_ms, draft.all_day, &draft.time_zone)?),
        );
    }
    let known = people(part);
    let known: Vec<&str> = known.iter().filter_map(|person| person["email"].as_str()).collect();
    let is_known: Vec<bool> = draft
        .attendees
        .iter()
        .map(|mail| known.contains(&mail.as_str()))
        .collect();
    part.props
        .retain(|prop| prop.name != "ATTENDEE" || prop.mail().is_none_or(|mail| draft.attendees.contains(&mail)));
    if invite {
        // Those only written down before are told from now on too.
        for prop in part.props.iter_mut().filter(|prop| prop.name == "ATTENDEE") {
            prop.set_param("SCHEDULE-AGENT", None);
        }
    }
    for (mail, known) in draft.attendees.iter().zip(is_known) {
        if known {
            continue;
        }
        let mut prop = Prop::new("ATTENDEE", format!("mailto:{mail}"));
        prop.set_param("ROLE", Some("REQ-PARTICIPANT"));
        prop.set_param("PARTSTAT", Some("NEEDS-ACTION"));
        if invite {
            prop.set_param("RSVP", Some("TRUE"));
        } else {
            prop.set_param("SCHEDULE-AGENT", Some("NONE"));
        }
        part.props.push(prop);
    }
    if !draft.attendees.is_empty()
        && part.get("ORGANIZER").is_none()
        && let Some(me) = me
    {
        part.props.push(Prop::new("ORGANIZER", format!("mailto:{me}")));
    }
    let sequence: i64 = part.text("SEQUENCE").parse().unwrap_or(0);
    part.set("SEQUENCE", Some(Prop::new("SEQUENCE", (sequence + 1).to_string())));
    part.set("DTSTAMP", Some(Prop::new("DTSTAMP", now())));
    part.set("LAST-MODIFIED", Some(Prop::new("LAST-MODIFIED", now())));
    Some(())
}

/// Adds the description of the draft's zone if the calendar has none.
fn with_zone(calendar: &mut Part, draft: &Draft) {
    let zone = draft.time_zone.as_str();
    let has = |part: &Part| part.name == "VTIMEZONE" && part.text("TZID") == zone;
    if !draft.all_day
        && zone != "UTC"
        && !calendar.parts.iter().any(has)
        && let Some(part) = zone_part(zone, draft.start_ms)
    {
        calendar.parts.insert(0, part);
    }
}

/// A new event's text.
pub fn created(uid: &str, draft: &Draft, me: Option<&str>, invite: bool) -> Option<String> {
    let mut calendar = Part::new("VCALENDAR");
    calendar.props = vec![
        Prop::new("VERSION", "2.0"),
        Prop::new("PRODID", "-//Ondaero//Ondaero Hub//EN"),
        Prop::new("CALSCALE", "GREGORIAN"),
    ];
    let zones = Zones::of(&calendar, "UTC");
    let mut event = Part::new("VEVENT");
    event.props = vec![Prop::new("UID", uid), Prop::new("CREATED", now())];
    fill(&mut event, draft, me, invite, &zones)?;
    event.set("SEQUENCE", Some(Prop::new("SEQUENCE", "0")));
    calendar.parts.push(event);
    with_zone(&mut calendar, draft);
    Some(calendar.to_string())
}

/// The moment an occurrence was first at, written as its event writes its start.
fn occurrence(name: &str, master: &Part, zones: &Zones, at: i64) -> Option<Prop> {
    let start = start_of(master, zones)?;
    let mut prop = time(name, at, start.all_day, &start.zone)?;
    if let Some(id) = master.get("DTSTART").and_then(|prop| prop.param("TZID")) {
        // Its own name of the zone, which its text describes.
        prop.set_param("TZID", Some(id));
        if let Some(local) = local_in(at, &start.zone) {
            prop.value = local.strftime("%Y%m%dT%H%M%S").to_string();
        }
    }
    Some(prop)
}

fn place(calendar: &Part, zones: &Zones, instance: Option<i64>) -> Option<usize> {
    calendar.parts.iter().position(|part| {
        part.name == "VEVENT"
            && match (part.get("RECURRENCE-ID"), instance) {
                (None, None) => true,
                (Some(prop), Some(at)) => when(&prop.value, prop, zones).and_then(|when| when.ms()) == Some(at),
                _ => false,
            }
    })
}

/// The text with one event changed; of a repeating one, only the occurrence `instance`.
pub fn updated(text: &str, instance: Option<i64>, draft: &Draft, me: Option<&str>, invite: bool) -> Option<String> {
    let mut calendar = parse(text).ok()?;
    let zones = Zones::of(&calendar, &draft.time_zone);
    let at = match place(&calendar, &zones, instance) {
        Some(at) => at,
        None => {
            let first = instance?;
            let mut part = calendar.parts[place(&calendar, &zones, None)?].clone();
            let mark = occurrence("RECURRENCE-ID", &part, &zones, first)?;
            let start = start_of(&part, &zones)?;
            let length = length(&part, &start, &zones);
            for name in ["RRULE", "RDATE", "EXDATE", "DURATION"] {
                part.set(name, None);
            }
            let id = mark.clone();
            part.set(
                "DTSTART",
                Some(Prop {
                    name: "DTSTART".into(),
                    ..mark
                }),
            );
            part.set(
                "DTEND",
                Some(time("DTEND", first + length, start.all_day, &start.zone)?),
            );
            part.set("RECURRENCE-ID", Some(id));
            calendar.parts.push(part);
            calendar.parts.len() - 1
        }
    };
    fill(&mut calendar.parts[at], draft, me, invite, &zones)?;
    with_zone(&mut calendar, draft);
    Some(calendar.to_string())
}

/// The text of a repeating event without the occurrence `at`.
pub fn without(text: &str, at: i64) -> Option<String> {
    let mut calendar = parse(text).ok()?;
    let zones = Zones::of(&calendar, "UTC");
    if let Some(changed) = place(&calendar, &zones, Some(at)) {
        calendar.parts.remove(changed);
    }
    let master = place(&calendar, &zones, None)?;
    let gone = occurrence("EXDATE", &calendar.parts[master], &zones, at)?;
    let master = &mut calendar.parts[master];
    master.props.push(gone);
    let sequence: i64 = master.text("SEQUENCE").parse().unwrap_or(0);
    master.set("SEQUENCE", Some(Prop::new("SEQUENCE", (sequence + 1).to_string())));
    master.set("DTSTAMP", Some(Prop::new("DTSTAMP", now())));
    Some(calendar.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn calendar(body: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{}\r\nEND:VCALENDAR\r\n",
            body.replace('\n', "\r\n")
        )
    }

    fn read(body: &str, from: &str, to: &str) -> Vec<Event> {
        let mut found = events(
            &calendar(body),
            "",
            "",
            &["me@example.test".into()],
            "Europe/Kyiv",
            (at(from), at(to)),
        )
        .unwrap();
        found.sort_by_key(|event| event.start_ms);
        found
    }

    fn starts(found: &[Event]) -> Vec<String> {
        let shown = |event: &Event| Timestamp::from_millisecond(event.start_ms).unwrap().to_string();
        found.iter().map(shown).collect()
    }

    const DAILY: &str = "BEGIN:VEVENT\nUID:d\nSUMMARY:Stand-up\\, daily\nDTSTART;TZID=Europe/Kyiv:20270326T090000\n\
        DURATION:PT30M\nRRULE:FREQ=DAILY;UNTIL=20270330T060000Z\nEXDATE;TZID=Europe/Kyiv:20270327T090000\nEND:VEVENT\n\
        BEGIN:VEVENT\nUID:d\nSUMMARY:Later\nRECURRENCE-ID:20270329T060000Z\nDTSTART;TZID=Europe/Kyiv:20270329T110000\n\
        DTEND;TZID=Europe/Kyiv:20270329T113000\nEND:VEVENT";

    #[test]
    fn a_repeating_event_stays_at_nine_when_the_clocks_change() {
        let found = read(DAILY, "2027-03-01T00:00Z", "2027-05-01T00:00Z");
        // The 27th is taken out; the 28th is summer time; the 29th was moved; the 30th is the last.
        assert_eq!(
            starts(&found),
            [
                "2027-03-26T07:00:00Z",
                "2027-03-28T06:00:00Z",
                "2027-03-29T08:00:00Z",
                "2027-03-30T06:00:00Z"
            ]
        );
        assert_eq!(found[0].title, "Stand-up, daily");
        assert_eq!(found[2].title, "Later");
        assert_eq!(found[2].instance, at("2027-03-29T06:00Z").to_string());
        assert!(
            found
                .iter()
                .all(|event| event.recurring && event.end_ms - event.start_ms == 30 * 60_000)
        );
    }

    #[test]
    fn whole_days_have_no_time_zone() {
        let body = "BEGIN:VEVENT\nUID:a\nSUMMARY:Trip\nDTSTART;VALUE=DATE:20270328\nDTEND;VALUE=DATE:20270330\nEND:VEVENT\n\
                    BEGIN:VEVENT\nUID:b\nSUMMARY:Birthday\nDTSTART;VALUE=DATE:20200229\nRRULE:FREQ=YEARLY\nEND:VEVENT";
        let found = read(body, "2027-03-01T00:00Z", "2028-12-01T00:00Z");
        assert_eq!(starts(&found), ["2027-03-28T00:00:00Z", "2028-02-29T00:00:00Z"]);
        assert!(found[0].all_day && found[0].time_zone.is_none());
        assert_eq!(found[0].end_ms - found[0].start_ms, 2 * DAY_MS);
        assert_eq!(found[1].end_ms - found[1].start_ms, DAY_MS);
    }

    #[test]
    fn zones_by_other_names_people_and_cancelled_events() {
        let body = "BEGIN:VTIMEZONE\nTZID:Mine\nX-LIC-LOCATION:America/New_York\nEND:VTIMEZONE\n\
            BEGIN:VEVENT\nUID:1\nDTSTART;TZID=\"Pacific Standard Time\":20270110T090000\nEND:VEVENT\n\
            BEGIN:VEVENT\nUID:2\nDTSTART;TZID=Mine:20270110T130000\nEND:VEVENT\n\
            BEGIN:VEVENT\nUID:3\nDTSTART:20270110T210000\nORGANIZER:mailto:Boss@Example.test\n\
            ATTENDEE;CN=\"Me; really\";PARTSTAT=DECLINED:MAILTO:me@example.test\nEND:VEVENT\n\
            BEGIN:VEVENT\nUID:4\nSTATUS:CANCELLED\nDTSTART:20270110T100000Z\nEND:VEVENT\n\
            BEGIN:VEVENT\nUID:5\nDTSTART:20270101T000000Z\nRRULE:FREQ=SECONDLY\nEND:VEVENT";
        let found = read(body, "2027-01-02T00:00Z", "2027-02-01T00:00Z");
        assert_eq!(
            starts(&found),
            ["2027-01-10T17:00:00Z", "2027-01-10T18:00:00Z", "2027-01-10T19:00:00Z"]
        );
        let theirs = &found[2];
        assert!(!theirs.mine && !theirs.busy);
        assert_eq!(theirs.organizer.as_deref(), Some("boss@example.test"));
        assert_eq!(theirs.attendees[0]["name"], "Me; really");
    }

    #[test]
    fn what_is_private_and_its_changed_occurrences() {
        let one = |class: &str| {
            let body = format!("BEGIN:VEVENT\nUID:1\n{class}DTSTART:20270110T090000Z\nEND:VEVENT");
            read(&body, "2027-01-02T00:00Z", "2027-02-01T00:00Z")[0].private
        };
        assert!(!one("") && !one("CLASS:PUBLIC\n") && !one("CLASS:public\n"));
        assert!(one("CLASS:PRIVATE\n") && one("CLASS:confidential\n") && one("CLASS:X-SECRET\n"));
        let series = DAILY.replacen("UID:d\n", "UID:d\nCLASS:PRIVATE\n", 1);
        let found = read(&series, "2027-03-01T00:00Z", "2027-05-01T00:00Z");
        assert!(found.len() == 4 && found.iter().all(|event| event.private));
        let opened = series.replace("SUMMARY:Later", "CLASS:PUBLIC\nSUMMARY:Later");
        let found = read(&opened, "2027-03-01T00:00Z", "2027-05-01T00:00Z");
        assert_eq!(found.iter().filter(|event| event.private).count(), 3);
        // Changing one leaves it private.
        let window = (at("2027-03-01T00:00Z"), at("2027-05-01T00:00Z"));
        let text = updated(&calendar(&series), Some(at("2027-03-28T06:00Z")), &draft(), None, false).unwrap();
        let found = events(&text, "/d", "", &[], "UTC", window).unwrap();
        assert!(found.iter().all(|event| event.private));
    }

    fn draft() -> Draft {
        Draft {
            title: "Обід; with, \\ friends\nsecond line".into(),
            description: "x".repeat(300),
            location: String::new(),
            all_day: false,
            start_ms: at("2027-07-01T09:00Z"),
            end_ms: at("2027-07-01T10:00Z"),
            time_zone: "Europe/Kyiv".into(),
            attendees: vec!["anna@example.test".into()],
        }
    }

    #[test]
    fn what_is_written_is_read_back() {
        let text = created("u1", &draft(), Some("me@example.test"), false).unwrap();
        assert!(text.split("\r\n").all(|line| line.len() <= 75), "{text}");
        assert!(text.contains("SCHEDULE-AGENT=NONE") && text.contains("ORGANIZER:mailto:me@example.test"));
        assert!(text.contains("DTSTART;TZID=Europe/Kyiv:20270701T120000"), "{text}");
        assert!(text.contains("BEGIN:DAYLIGHT") && text.contains("TZOFFSETTO:+0300"));
        let found = events(
            &text,
            "/x.ics",
            "e",
            &["me@example.test".into()],
            "UTC",
            (0, i64::MAX / 4),
        )
        .unwrap();
        assert_eq!(
            (found[0].title.as_str(), found[0].start_ms),
            (draft().title.as_str(), draft().start_ms)
        );
        assert_eq!(found[0].description, draft().description);
        assert!(found[0].mine);
        // Inviting leaves the sending to the server.
        let text = created("u1", &draft(), Some("me@example.test"), true).unwrap();
        assert!(text.contains("RSVP=TRUE") && !text.contains("SCHEDULE-AGENT"));
    }

    #[test]
    fn one_occurrence_is_changed_or_taken_out() {
        let text = calendar(DAILY).replace("UID:d\r\n", "UID:d\r\nX-KEEP:yes\r\n");
        let window = (at("2027-03-01T00:00Z"), at("2027-05-01T00:00Z"));
        let first = at("2027-03-28T06:00Z");
        let mut change = draft();
        (change.start_ms, change.end_ms) = (at("2027-03-28T12:00Z"), at("2027-03-28T13:00Z"));
        change.attendees.clear();
        let text = updated(&text, Some(first), &change, None, false).unwrap();
        let mut found = events(&text, "/d", "", &[], "UTC", window).unwrap();
        found.sort_by_key(|event| event.start_ms);
        assert_eq!(
            starts(&found),
            [
                "2027-03-26T07:00:00Z",
                "2027-03-28T12:00:00Z",
                "2027-03-29T08:00:00Z",
                "2027-03-30T06:00:00Z"
            ]
        );
        assert_eq!(text.matches("X-KEEP:yes").count(), 3);
        // Changed once more, it is still one.
        change.title = "Again".into();
        let text = updated(&text, Some(first), &change, None, false).unwrap();
        assert_eq!(text.matches("BEGIN:VEVENT").count(), 3);
        let text = without(&text, first).unwrap();
        let text = without(&text, at("2027-03-26T07:00Z")).unwrap();
        let mut found = events(&text, "/d", "", &[], "UTC", window).unwrap();
        found.sort_by_key(|event| event.start_ms);
        assert_eq!(starts(&found), ["2027-03-29T08:00:00Z", "2027-03-30T06:00:00Z"]);
    }

    #[test]
    fn what_is_no_calendar() {
        for text in [
            "",
            "<html></html>",
            "BEGIN:VEVENT\nEND:VEVENT",
            "BEGIN:VCALENDAR\nVERSION:2.0",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
        let deep = "BEGIN:VCALENDAR\n".repeat(50);
        assert!(parse(&deep).is_err());
    }
}
