//! The sim backend's own guarantees: ordering of tasks and timers, and time as the app sees it.

use std::time::{Duration, UNIX_EPOCH};

use punk_runtime_caps::Clock;
use punk_runtime_tui::{App, Buffer, Cmd, Event, Rect};
use punk_runtime_tui_sim::{Sim, SimClock};

/// Records every message with the clock reading at the time it arrived.
struct Recorder {
    clock: SimClock,
    seen: Vec<(&'static str, Duration)>,
    start: Option<Cmd<&'static str>>,
    on: fn(&'static str) -> Cmd<&'static str>,
}

impl App for Recorder {
    type Msg = &'static str;
    fn start(&mut self) -> Cmd<&'static str> {
        self.start.take().unwrap_or(Cmd::None)
    }
    fn update(&mut self, event: Event<&'static str>) -> Cmd<&'static str> {
        match event {
            Event::Msg(m) => {
                self.seen.push((m, self.clock.elapsed()));
                (self.on)(m)
            }
            Event::Resize(..) => Cmd::None,
            _ => Cmd::Quit,
        }
    }
    fn view(&self, _: Rect, _: &mut Buffer) {}
}

fn sim(start: Cmd<&'static str>, on: fn(&'static str) -> Cmd<&'static str>) -> Sim<Recorder> {
    let clock = SimClock::at(UNIX_EPOCH);
    let app = Recorder {
        clock: clock.clone(),
        seen: Vec::new(),
        start: Some(start),
        on,
    };
    Sim::new(app, clock, 10, 2)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn timers_fire_in_deadline_order_at_their_own_time() {
    let mut sim = sim(
        Cmd::Batch(vec![
            Cmd::After(ms(30), "c"),
            Cmd::After(ms(10), "a"),
            Cmd::After(ms(10), "b"),
        ]),
        |_| Cmd::None,
    );
    sim.advance(ms(20));
    assert_eq!(sim.app().seen, [("a", ms(10)), ("b", ms(10))]);
    assert_eq!(sim.pending_timers(), 1);
    sim.advance(ms(100));
    assert_eq!(sim.app().seen.last(), Some(&("c", ms(30))));
}

#[test]
fn a_timer_set_by_a_timer_counts_from_when_it_fired() {
    let mut sim = sim(Cmd::After(ms(10), "tick"), |m| match m {
        "tick" => Cmd::After(ms(10), "tock"),
        _ => Cmd::None,
    });
    sim.advance(ms(25));
    assert_eq!(sim.app().seen, [("tick", ms(10)), ("tock", ms(20))]);
}

#[test]
fn tasks_run_inline_in_order_and_their_commands_follow() {
    let sim = sim(
        Cmd::Batch(vec![Cmd::task(|| "one"), Cmd::task(|| "two")]),
        |m| match m {
            "one" => Cmd::task(|| "three"),
            _ => Cmd::None,
        },
    );
    let order: Vec<_> = sim.app().seen.iter().map(|(m, _)| *m).collect();
    assert_eq!(order, ["one", "two", "three"]);
}

#[test]
fn nothing_runs_after_quit() {
    let mut sim = sim(Cmd::Batch(vec![Cmd::Quit, Cmd::task(|| "late")]), |_| {
        Cmd::None
    });
    assert!(sim.quit());
    sim.key('x');
    assert!(sim.app().seen.is_empty());
}

/// Records the events it gets, not just messages.
struct Events(Vec<String>);

impl App for Events {
    type Msg = &'static str;
    fn start(&mut self) -> Cmd<&'static str> {
        Cmd::Batch(vec![Cmd::serial(|| "one"), Cmd::serial(|| "two")])
    }
    fn update(&mut self, event: Event<&'static str>) -> Cmd<&'static str> {
        self.0.push(format!("{event:?}"));
        Cmd::None
    }
    fn view(&self, _: Rect, _: &mut Buffer) {}
}

#[test]
fn the_first_event_is_the_size_then_serial_tasks_in_order() {
    let sim = Sim::new(Events(Vec::new()), SimClock::at(UNIX_EPOCH), 80, 24);
    assert_eq!(
        sim.app().0,
        ["Resize(80, 24)", "Msg(\"one\")", "Msg(\"two\")"]
    );
}

#[test]
fn progress_arrives_in_order_before_the_result() {
    let sim = sim(
        Cmd::Batch(vec![
            Cmd::task_with_progress(|p| {
                p.send("reading");
                p.send("uploading");
                "done"
            }),
            Cmd::serial_with_progress(|p| {
                p.send("serial step");
                "serial done"
            }),
        ]),
        |_| Cmd::None,
    );
    let seen: Vec<&str> = sim.app().seen.iter().map(|(m, _)| *m).collect();
    assert_eq!(
        seen,
        ["reading", "uploading", "done", "serial step", "serial done"]
    );
}
