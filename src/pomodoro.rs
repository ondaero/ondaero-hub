// SPDX-License-Identifier: GPL-3.0-or-later
//! The shared timer: isle-core's Pomodoro (crates/isle-core/src/pomodoro.rs), kept by the hub for every device.
//!
//! Times are absolute (ms since the epoch), so a device draws the time left from `ends_at_ms` by itself; only a
//! change crosses the network. The JSON is isle-core's `TimerState` and `PomodoroConfig`, field for field.

use serde_json::{Value, json};

use crate::py::{self, Object};

pub const MINUTE_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Focus,
    ShortBreak,
    LongBreak,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Focus => "focus",
            Phase::ShortBreak => "short_break",
            Phase::LongBreak => "long_break",
        }
    }

    pub fn parse(text: &str) -> Option<Phase> {
        match text {
            "idle" => Some(Phase::Idle),
            "focus" => Some(Phase::Focus),
            "short_break" => Some(Phase::ShortBreak),
            "long_break" => Some(Phase::LongBreak),
            _ => None,
        }
    }
}

/// (the phase that finished, the next one).
pub type Transition = (Phase, Phase);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub focus_minutes: i64,
    pub short_break_minutes: i64,
    pub long_break_minutes: i64,
    pub sessions_before_long_break: i64,
    pub auto_start_breaks: bool,
    pub auto_start_focus: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            focus_minutes: 25,
            short_break_minutes: 5,
            long_break_minutes: 15,
            sessions_before_long_break: 4,
            auto_start_breaks: true,
            auto_start_focus: false,
        }
    }
}

impl Config {
    pub fn duration_ms(&self, phase: Phase) -> i64 {
        let minutes = match phase {
            Phase::ShortBreak => self.short_break_minutes,
            Phase::LongBreak => self.long_break_minutes,
            Phase::Focus | Phase::Idle => self.focus_minutes,
        };
        minutes.max(1) * MINUTE_MS
    }

    /// The defaults, with what `data` gives that makes sense.
    pub fn of(data: &Object) -> Config {
        let mut base = Config::default();
        let number = |key: &str| match data.get(key) {
            Some(Value::Number(number)) => number.as_i64().filter(|value| (1..=240).contains(value)),
            _ => None,
        };
        if let Some(value) = number("focus_minutes") {
            base.focus_minutes = value;
        }
        if let Some(value) = number("short_break_minutes") {
            base.short_break_minutes = value;
        }
        if let Some(value) = number("long_break_minutes") {
            base.long_break_minutes = value;
        }
        if let Some(value) = number("sessions_before_long_break") {
            base.sessions_before_long_break = value;
        }
        if let Some(Value::Bool(flag)) = data.get("auto_start_breaks") {
            base.auto_start_breaks = *flag;
        }
        if let Some(Value::Bool(flag)) = data.get("auto_start_focus") {
            base.auto_start_focus = *flag;
        }
        base
    }

    pub fn json(&self) -> Value {
        json!({
            "focus_minutes": self.focus_minutes,
            "short_break_minutes": self.short_break_minutes,
            "long_break_minutes": self.long_break_minutes,
            "sessions_before_long_break": self.sessions_before_long_break,
            "auto_start_breaks": self.auto_start_breaks,
            "auto_start_focus": self.auto_start_focus,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pomodoro {
    pub config: Config,
    pub phase: Phase,
    pub ends_at_ms: Option<i64>,
    pub started_at_ms: Option<i64>,
    pub remaining_ms: i64,
    pub duration_ms: i64,
    pub completed_sessions: i64,
}

impl Default for Pomodoro {
    fn default() -> Self {
        Pomodoro {
            config: Config::default(),
            phase: Phase::Idle,
            ends_at_ms: None,
            started_at_ms: None,
            remaining_ms: 0,
            duration_ms: 0,
            completed_sessions: 0,
        }
    }
}

impl Pomodoro {
    /// isle-core's TimerState and its config, as the devices get them.
    pub fn state(&self, now: i64) -> Value {
        let idle = self.phase == Phase::Idle;
        json!({
            "phase": self.phase.as_str(),
            "running": self.ends_at_ms.is_some(),
            "ends_at_ms": self.ends_at_ms,
            "started_at_ms": self.started_at_ms,
            "remaining_ms": self.remaining(now),
            "duration_ms": if idle { self.config.duration_ms(Phase::Focus) } else { self.duration_ms },
            "completed_sessions": self.completed_sessions,
            "config": self.config.json(),
        })
    }

    pub fn remaining(&self, now: i64) -> i64 {
        match self.ends_at_ms {
            Some(ends) => (ends - now).max(0),
            None if self.phase == Phase::Idle => self.config.duration_ms(Phase::Focus),
            None => self.remaining_ms,
        }
    }

    /// Starts a focus session from idle, or resumes a paused phase.
    pub fn start(&mut self, now: i64) {
        if self.ends_at_ms.is_some() {
            return;
        }
        if self.phase == Phase::Idle {
            self.enter(Phase::Focus, now, true);
        } else {
            if self.started_at_ms.is_none() {
                self.started_at_ms = Some(now);
            }
            self.ends_at_ms = Some(now + self.remaining_ms);
        }
    }

    pub fn start_phase(&mut self, phase: &str, now: i64) {
        match Phase::parse(phase) {
            Some(Phase::Idle) => self.stop(),
            Some(phase) => self.enter(phase, now, true),
            None => {}
        }
    }

    pub fn pause(&mut self, now: i64) {
        if let Some(ends) = self.ends_at_ms.take() {
            self.remaining_ms = (ends - now).max(0);
        }
    }

    pub fn stop(&mut self) {
        let config = self.config.clone();
        *self = Pomodoro {
            config,
            ..Pomodoro::default()
        };
    }

    /// Ends the phase early; a skipped focus session does not count.
    pub fn skip(&mut self, now: i64) -> Option<Transition> {
        if self.phase == Phase::Idle {
            None
        } else {
            Some(self.advance(now, false))
        }
    }

    /// The next phase, if the running one has ended.
    pub fn tick(&mut self, now: i64) -> Option<Transition> {
        match self.ends_at_ms {
            Some(ends) if now >= ends => Some(self.advance(now, true)),
            _ => None,
        }
    }

    fn advance(&mut self, now: i64, completed: bool) -> Transition {
        let finished = self.phase;
        let (following, autostart) = match finished {
            Phase::Focus => {
                if completed {
                    self.completed_sessions += 1;
                }
                let every = self.config.sessions_before_long_break.max(1);
                let long = completed && self.completed_sessions % every == 0;
                (
                    if long { Phase::LongBreak } else { Phase::ShortBreak },
                    self.config.auto_start_breaks,
                )
            }
            Phase::LongBreak => {
                self.completed_sessions = 0;
                (Phase::Focus, self.config.auto_start_focus)
            }
            _ => (Phase::Focus, self.config.auto_start_focus),
        };
        self.enter(following, now, autostart);
        (finished, following)
    }

    fn enter(&mut self, phase: Phase, now: i64, running: bool) {
        let duration = self.config.duration_ms(phase);
        self.phase = phase;
        self.duration_ms = duration;
        self.remaining_ms = duration;
        self.ends_at_ms = running.then_some(now + duration);
        self.started_at_ms = running.then_some(now);
    }

    /// A device's ask: start, pause, stop, skip, phase (`args.phase`), config, set (a dump).
    pub fn apply(&mut self, action: &str, args: &Object, now: i64) -> Option<Transition> {
        match action {
            "start" => self.start(now),
            "pause" => self.pause(now),
            "stop" => self.stop(),
            "skip" => return self.skip(now),
            "phase" => self.start_phase(&py::text_of(args, "phase", ""), now),
            "config" => self.config = Config::of(args),
            // A device's own timer, whole (Isle on Windows keeps one): the latest word wins.
            "set" => *self = Pomodoro::load(args),
            _ => {}
        }
        None
    }

    pub fn dump(&self) -> Value {
        json!({
            "config": self.config.json(),
            "phase": self.phase.as_str(),
            "ends_at_ms": self.ends_at_ms,
            "started_at_ms": self.started_at_ms,
            "remaining_ms": self.remaining_ms,
            "duration_ms": self.duration_ms,
            "completed_sessions": self.completed_sessions,
        })
    }

    pub fn load(data: &Object) -> Pomodoro {
        let empty = Object::new();
        let config = match data.get("config") {
            Some(Value::Object(config)) => config,
            _ => &empty,
        };
        let mut timer = Pomodoro {
            config: Config::of(config),
            ..Pomodoro::default()
        };
        if let Some(phase) = data.get("phase").and_then(Value::as_str).and_then(Phase::parse) {
            timer.phase = phase;
        }
        let int = |key: &str| match data.get(key) {
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        };
        timer.ends_at_ms = int("ends_at_ms");
        timer.started_at_ms = int("started_at_ms");
        if let Some(value) = int("remaining_ms") {
            timer.remaining_ms = value;
        }
        if let Some(value) = int("duration_ms") {
            timer.duration_ms = value;
        }
        if let Some(value) = int("completed_sessions") {
            timer.completed_sessions = value;
        }
        timer
    }
}
