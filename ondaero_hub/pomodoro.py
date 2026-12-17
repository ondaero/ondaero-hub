# SPDX-License-Identifier: GPL-3.0-or-later
"""The shared timer: isle-core's Pomodoro (crates/isle-core/src/pomodoro.rs), kept by the server for every device.

Times are absolute (ms since the epoch), so a device draws the time left from `ends_at_ms` by itself; only a change
crosses the network. The JSON is isle-core's `TimerState` and `PomodoroConfig`, field for field.
"""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
from typing import Any

MINUTE_MS = 60_000
PHASES = ("idle", "focus", "short_break", "long_break")


@dataclass(slots=True)
class Config:
    focus_minutes: int = 25
    short_break_minutes: int = 5
    long_break_minutes: int = 15
    sessions_before_long_break: int = 4
    auto_start_breaks: bool = True
    auto_start_focus: bool = False

    def duration_ms(self, phase: str) -> int:
        minutes = {
            "focus": self.focus_minutes,
            "short_break": self.short_break_minutes,
            "long_break": self.long_break_minutes,
        }.get(phase, self.focus_minutes)
        return max(1, minutes) * MINUTE_MS

    @classmethod
    def of(cls, data: dict[str, Any]) -> Config:
        base = cls()
        for key in ("focus_minutes", "short_break_minutes", "long_break_minutes", "sessions_before_long_break"):
            value = data.get(key)
            if isinstance(value, int) and 1 <= value <= 240:
                setattr(base, key, value)
        for key in ("auto_start_breaks", "auto_start_focus"):
            if isinstance(data.get(key), bool):
                setattr(base, key, data[key])
        return base


@dataclass(slots=True)
class Pomodoro:
    config: Config = field(default_factory=Config)
    phase: str = "idle"
    ends_at_ms: int | None = None
    started_at_ms: int | None = None
    remaining_ms: int = 0
    duration_ms: int = 0
    completed_sessions: int = 0

    def state(self, now: int) -> dict[str, Any]:
        """isle-core's TimerState and its config, as the devices get them."""
        idle = self.phase == "idle"
        return {
            "phase": self.phase,
            "running": self.ends_at_ms is not None,
            "ends_at_ms": self.ends_at_ms,
            "started_at_ms": self.started_at_ms,
            "remaining_ms": self.remaining(now),
            "duration_ms": self.config.duration_ms("focus") if idle else self.duration_ms,
            "completed_sessions": self.completed_sessions,
            "config": asdict(self.config),
        }

    def remaining(self, now: int) -> int:
        if self.ends_at_ms is not None:
            return max(0, self.ends_at_ms - now)
        if self.phase == "idle":
            return self.config.duration_ms("focus")
        return self.remaining_ms

    def start(self, now: int) -> None:
        """Starts a focus session from idle, or resumes a paused phase."""
        if self.ends_at_ms is not None:
            return
        if self.phase == "idle":
            self._enter("focus", now, running=True)
        else:
            if self.started_at_ms is None:
                self.started_at_ms = now
            self.ends_at_ms = now + self.remaining_ms

    def start_phase(self, phase: str, now: int) -> None:
        if phase == "idle":
            self.stop()
        elif phase in PHASES:
            self._enter(phase, now, running=True)

    def pause(self, now: int) -> None:
        if self.ends_at_ms is not None:
            self.remaining_ms = max(0, self.ends_at_ms - now)
            self.ends_at_ms = None

    def stop(self) -> None:
        config = self.config
        self.phase, self.ends_at_ms, self.started_at_ms = "idle", None, None
        self.remaining_ms = self.duration_ms = self.completed_sessions = 0
        self.config = config

    def skip(self, now: int) -> tuple[str, str] | None:
        """Ends the phase early; a skipped focus session does not count."""
        return None if self.phase == "idle" else self._advance(now, completed=False)

    def tick(self, now: int) -> tuple[str, str] | None:
        """The next phase, if the running one has ended: (finished, next)."""
        if self.ends_at_ms is not None and now >= self.ends_at_ms:
            return self._advance(now, completed=True)
        return None

    def _advance(self, now: int, completed: bool) -> tuple[str, str]:
        finished = self.phase
        if finished == "focus":
            if completed:
                self.completed_sessions += 1
            every = max(1, self.config.sessions_before_long_break)
            long = completed and self.completed_sessions % every == 0
            following, autostart = ("long_break" if long else "short_break"), self.config.auto_start_breaks
        elif finished == "long_break":
            self.completed_sessions = 0
            following, autostart = "focus", self.config.auto_start_focus
        else:
            following, autostart = "focus", self.config.auto_start_focus
        self._enter(following, now, running=autostart)
        return finished, following

    def _enter(self, phase: str, now: int, running: bool) -> None:
        duration = self.config.duration_ms(phase)
        self.phase, self.duration_ms, self.remaining_ms = phase, duration, duration
        self.ends_at_ms = now + duration if running else None
        self.started_at_ms = now if running else None

    def apply(self, action: str, args: dict[str, Any], now: int) -> tuple[str, str] | None:
        """A device's ask: start, pause, stop, skip, phase (args.phase), config, set (a dump)."""
        match action:
            case "start":
                self.start(now)
            case "pause":
                self.pause(now)
            case "stop":
                self.stop()
            case "skip":
                return self.skip(now)
            case "phase":
                self.start_phase(str(args.get("phase", "")), now)
            case "config":
                self.config = Config.of(args)
            case "set":
                # A device's own timer, whole (Isle on Windows keeps one): the latest word wins.
                given = Pomodoro.load(args)
                for key in ("config", "phase", "ends_at_ms", "started_at_ms", "remaining_ms", "duration_ms"):
                    setattr(self, key, getattr(given, key))
                self.completed_sessions = given.completed_sessions
        return None

    def dump(self) -> dict[str, Any]:
        return {
            "config": asdict(self.config),
            "phase": self.phase,
            "ends_at_ms": self.ends_at_ms,
            "started_at_ms": self.started_at_ms,
            "remaining_ms": self.remaining_ms,
            "duration_ms": self.duration_ms,
            "completed_sessions": self.completed_sessions,
        }

    @classmethod
    def load(cls, data: dict[str, Any]) -> Pomodoro:
        timer = cls(config=Config.of(data.get("config") or {}))
        if data.get("phase") in PHASES:
            timer.phase = data["phase"]
        for key in ("ends_at_ms", "started_at_ms"):
            if isinstance(data.get(key), int):
                setattr(timer, key, data[key])
        for key in ("remaining_ms", "duration_ms", "completed_sessions"):
            if isinstance(data.get(key), int):
                setattr(timer, key, data[key])
        return timer
