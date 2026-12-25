//! One pick at a time: opens a pick on its outputs' surfaces, ends it when
//! they have left the screen, and only then starts the next one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rune::DisplayId;
use tokio::sync::oneshot;

use super::state::Session;
use super::{Choice, Output, PickRequest};
use crate::capture::model::{Target, TargetMode};
use crate::capture::protocol::TargetKind;

/// One output's surface.
pub(super) trait Stage: Send + Sync {
    /// Whether it may still be shown. A surface that failed once does not
    /// report failing again.
    fn usable(&self) -> bool;
    fn show(&self, pane: Pane, display: DisplayId);
    /// Drops `gone` once the compositor has taken the surface away.
    fn hide(&self, gone: Gone);
    fn redraw(&self);
    fn close(&self);
}

/// A display connected now.
pub(super) struct Connected {
    pub(super) name: String,
    pub(super) id: DisplayId,
    pub(super) size: (u32, u32),
}

type Reply = oneshot::Sender<Choice>;

/// Dropped once its pick has started or is cancelled.
pub(super) type Unstarted = Box<dyn Send>;

pub(super) struct Host {
    pub(super) make: Box<dyn Fn() -> Arc<dyn Stage> + Send>,
    pub(super) connected: Box<dyn Fn() -> Vec<Connected> + Send>,
    /// Has [`Host::advance`] called on the UI thread.
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    /// By output name. Kept between picks, so that opening does not build
    /// a renderer.
    pub(super) stages: HashMap<String, Arc<dyn Stage>>,
    /// The latest pick, which may be over.
    pub(super) live: Option<Arc<Live>>,
    /// Starts when `live` has left the screen.
    pub(super) waiting: Option<(PickRequest, Reply, Unstarted)>,
}

impl Host {
    pub(super) fn warm(&mut self) {
        for display in (self.connected)() {
            self.stage(&display.name);
        }
    }

    fn stage(&mut self, name: &str) -> Arc<dyn Stage> {
        if let Some(stage) = self.stages.get(name) {
            if stage.usable() {
                return stage.clone();
            }
            stage.close();
        }
        let stage = (self.make)();
        self.stages.insert(name.to_owned(), stage.clone());
        stage
    }

    /// Cancels the open pick and any waiting one.
    pub(super) fn cancel(&mut self) {
        if let Some((_, reply, _)) = self.waiting.take() {
            let _ = reply.send(Choice::Cancelled);
        }
        if let Some(live) = &self.live {
            live.revoke();
        }
    }

    /// The rectangles every unanswered pick was given no longer describe the
    /// desktop.
    pub(super) fn displays_changed(&mut self) {
        self.cancel();
        let connected = (self.connected)();
        self.stages.retain(|name, stage| {
            let keep = connected.iter().any(|display| display.name == *name);
            if !keep {
                stage.close();
            }
            keep
        });
        self.warm();
    }

    pub(super) fn pick(&mut self, request: PickRequest, reply: Reply, unstarted: Unstarted) {
        self.cancel();
        self.waiting = Some((request, reply, unstarted));
        self.advance();
    }

    /// Starts the waiting pick, unless the last one is still on screen.
    pub(super) fn advance(&mut self) {
        if self.live.as_ref().is_some_and(|live| !live.settled()) {
            return;
        }
        if let Some((request, reply, unstarted)) = self.waiting.take() {
            self.start(request, reply);
            drop(unstarted);
        }
    }

    fn start(&mut self, request: PickRequest, reply: Reply) {
        self.live = None;
        if request.kind == TargetKind::Monitor
            && let [only] = request.outputs.as_slice()
        {
            let _ = reply.send(Choice::Target(whole(only)));
            return;
        }
        let connected = (self.connected)();
        let mut outputs = Vec::new();
        let mut stages = Vec::new();
        let mut displays = Vec::new();
        for output in request.outputs {
            let Some(display) = connected.iter().find(|d| d.name == output.name) else {
                continue;
            };
            stages.push(self.stage(&output.name));
            displays.push(display.id.clone());
            outputs.push((output, Some(display.size)));
        }
        if stages.is_empty() {
            let _ = reply.send(Choice::Failed("no output to choose from".into()));
            return;
        }
        let live = Arc::new(Live {
            session: Mutex::new(Session::new(
                request.kind,
                outputs,
                request.windows,
                request.focused_output.as_deref(),
            )),
            ending: Mutex::new(Ending {
                reply: Some(reply),
                choice: None,
                on_screen: stages.len(),
            }),
            stages,
            wake: self.wake.clone(),
        });
        self.live = Some(live.clone());
        for (screen, (stage, display)) in live.stages.iter().zip(displays).enumerate() {
            let pane = Pane {
                live: live.clone(),
                screen,
            };
            stage.show(pane, display);
        }
    }
}

/// The choice of a whole output, made without showing anything.
fn whole(output: &Output) -> Target {
    Target {
        mode: TargetMode::Display,
        output: output.name.clone(),
        frame: output.frame,
        scale: output.scale,
        ..Target::default()
    }
}

/// One open picker, shared by its surfaces.
pub(super) struct Live {
    pub(super) session: Mutex<Session>,
    stages: Vec<Arc<dyn Stage>>,
    ending: Mutex<Ending>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

struct Ending {
    reply: Option<Reply>,
    /// What to send when nothing is on screen.
    choice: Option<Choice>,
    on_screen: usize,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Live {
    /// Ends the pick with `choice`, unless it is ending already.
    pub(super) fn finish(self: &Arc<Self>, choice: Choice) {
        {
            let mut ending = lock(&self.ending);
            if ending.choice.is_some() {
                return;
            }
            ending.choice = Some(choice);
        }
        for stage in &self.stages {
            stage.hide(Gone(self.clone()));
        }
    }

    /// Cancels the pick, even one whose target is chosen but not yet sent.
    fn revoke(self: &Arc<Self>) {
        self.finish(Choice::Cancelled);
        let mut ending = lock(&self.ending);
        if matches!(ending.choice, Some(Choice::Target(_))) {
            ending.choice = Some(Choice::Cancelled);
        }
    }

    pub(super) fn act(
        self: &Arc<Self>,
        screen: usize,
        step: impl FnOnce(&mut Session, usize) -> Option<Choice>,
    ) {
        let (choice, stale) = {
            let mut session = lock(&self.session);
            let before = session.scenes();
            let choice = step(&mut session, screen);
            let after = session.scenes();
            let stale: Vec<usize> = (0..after.len())
                .filter(|&other| other != screen && before[other] != after[other])
                .collect();
            (choice, stale)
        };
        if let Some(choice) = choice {
            self.finish(choice);
            return;
        }
        for other in stale {
            self.stages[other].redraw();
        }
    }

    fn settled(&self) -> bool {
        lock(&self.ending).on_screen == 0
    }

    fn one_gone(&self) {
        {
            let mut ending = lock(&self.ending);
            ending.on_screen = ending.on_screen.saturating_sub(1);
            if ending.on_screen > 0 {
                return;
            }
            if let (Some(reply), Some(choice)) = (ending.reply.take(), ending.choice.clone()) {
                let _ = reply.send(choice);
            }
        }
        (self.wake)();
    }
}

/// Counts one surface off the screen when dropped. Rune drops a hide's
/// callback unrun when the surface or the connection is lost, and the caller
/// must hear back then too.
pub(super) struct Gone(pub(super) Arc<Live>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.one_gone();
    }
}

/// One output's part in an open picker.
#[derive(Clone)]
pub(super) struct Pane {
    pub(super) live: Arc<Live>,
    pub(super) screen: usize,
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::oneshot::error::TryRecvError;

    use super::super::state::Key;
    use super::*;
    use crate::capture::model::Rect;

    #[derive(Default)]
    struct Fake {
        broken: AtomicBool,
        closed: AtomicBool,
        pane: Mutex<Option<Pane>>,
        leaving: Mutex<Vec<Gone>>,
    }

    impl Stage for Fake {
        fn usable(&self) -> bool {
            !self.broken.load(Ordering::Relaxed)
        }
        fn show(&self, pane: Pane, _: DisplayId) {
            *lock(&self.pane) = Some(pane);
        }
        fn hide(&self, gone: Gone) {
            lock(&self.leaving).push(gone);
        }
        fn redraw(&self) {}
        fn close(&self) {
            self.closed.store(true, Ordering::Relaxed);
            lock(&self.leaving).clear();
        }
    }

    impl Fake {
        fn on_screen(&self) -> bool {
            lock(&self.pane).is_some()
        }

        /// The compositor takes the surface away.
        fn vanish(&self) {
            *lock(&self.pane) = None;
            let leaving = std::mem::take(&mut *lock(&self.leaving));
            drop(leaving);
        }
    }

    struct Rig {
        host: Host,
        made: Arc<Mutex<Vec<Arc<Fake>>>>,
        woken: Arc<AtomicBool>,
        names: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Rig {
        fn new() -> Self {
            let made = Arc::new(Mutex::new(Vec::new()));
            let woken = Arc::new(AtomicBool::new(false));
            let names = Arc::new(Mutex::new(vec!["DP-1", "DP-2"]));
            let (shelf, bell, plugged) = (made.clone(), woken.clone(), names.clone());
            let host = Host {
                make: Box::new(move || {
                    let fake = Arc::new(Fake::default());
                    lock(&shelf).push(fake.clone());
                    fake
                }),
                connected: Box::new(move || {
                    let names = lock(&plugged);
                    (1..)
                        .zip(names.iter())
                        .map(|(id, name)| Connected {
                            name: (*name).to_owned(),
                            id: DisplayId::from_raw(id),
                            size: (1000, 800),
                        })
                        .collect()
                }),
                wake: Arc::new(move || bell.store(true, Ordering::Relaxed)),
                stages: HashMap::new(),
                live: None,
                waiting: None,
            };
            Self {
                host,
                made,
                woken,
                names,
            }
        }

        fn pick(&mut self, kind: TargetKind, names: &[&str]) -> oneshot::Receiver<Choice> {
            self.watched_pick(kind, names, Box::new(()))
        }

        fn watched_pick(
            &mut self,
            kind: TargetKind,
            names: &[&str],
            unstarted: Unstarted,
        ) -> oneshot::Receiver<Choice> {
            let outputs = names.iter().map(|name| Output {
                name: (*name).to_owned(),
                frame: Rect {
                    width: 1000.0,
                    height: 800.0,
                    ..Rect::default()
                },
                scale: 1.0,
            });
            let request = PickRequest {
                kind,
                outputs: outputs.collect(),
                ..PickRequest::default()
            };
            let (reply, choice) = oneshot::channel();
            self.host.pick(request, reply, unstarted);
            choice
        }

        fn fake(&self, index: usize) -> Arc<Fake> {
            lock(&self.made)[index].clone()
        }

        fn live(&self) -> Arc<Live> {
            self.host.live.clone().expect("a pick")
        }

        /// Runs what the UI thread was asked for.
        fn turn(&mut self) {
            if self.woken.swap(false, Ordering::Relaxed) {
                self.host.advance();
            }
        }
    }

    const BOTH: &[&str] = &["DP-1", "DP-2"];

    fn unsent(choice: &mut oneshot::Receiver<Choice>) -> bool {
        choice.try_recv() == Err(TryRecvError::Empty)
    }

    fn is_target(choice: &Result<Choice, TryRecvError>) -> bool {
        matches!(choice, Ok(Choice::Target(_)))
    }

    #[test]
    fn a_choice_is_sent_when_the_last_surface_is_gone() {
        let mut rig = Rig::new();
        let mut choice = rig.pick(TargetKind::Region, BOTH);
        rig.live().act(0, |s, _| s.key(Key::WholeOutput));
        rig.fake(0).vanish();
        assert!(unsent(&mut choice));
        rig.fake(1).vanish();
        assert!(is_target(&choice.try_recv()));
    }

    #[test]
    fn a_single_monitor_pick_waits_for_the_picker_before_it_to_leave() {
        let mut rig = Rig::new();
        let mut first = rig.pick(TargetKind::Region, BOTH);
        let mut second = rig.pick(TargetKind::Monitor, &["DP-1"]);
        rig.turn();
        assert!(unsent(&mut first) && unsent(&mut second));
        rig.fake(0).vanish();
        rig.turn();
        assert!(unsent(&mut first) && unsent(&mut second));
        rig.fake(1).vanish();
        assert_eq!(first.try_recv(), Ok(Choice::Cancelled));
        rig.turn();
        assert!(is_target(&second.try_recv()));
    }

    #[test]
    fn a_shown_pick_opens_after_the_one_before_it_has_left() {
        let mut rig = Rig::new();
        let _first = rig.pick(TargetKind::Region, BOTH);
        let before = rig.live();
        let mut second = rig.pick(TargetKind::Region, BOTH);
        rig.turn();
        assert!(Arc::ptr_eq(&before, &rig.live()));
        rig.fake(0).vanish();
        rig.fake(1).vanish();
        rig.turn();
        assert!(!Arc::ptr_eq(&before, &rig.live()));
        assert!(rig.fake(0).on_screen() && rig.fake(1).on_screen());
        assert!(unsent(&mut second));
    }

    #[test]
    fn a_pick_counts_as_unstarted_until_it_starts_or_is_cancelled() {
        for cancelled in [false, true] {
            let mut rig = Rig::new();
            let watch = Arc::new(());
            let is_watched = || Arc::strong_count(&watch) == 2;
            let _first = rig.watched_pick(TargetKind::Region, BOTH, Box::new(watch.clone()));
            assert!(!is_watched(), "the user may take any time");

            let monitor = (TargetKind::Monitor, ["DP-1"]);
            let _second = rig.watched_pick(monitor.0, &monitor.1, Box::new(watch.clone()));
            rig.fake(0).vanish();
            rig.turn();
            assert!(is_watched(), "the first one is still on screen");
            if cancelled {
                rig.host.cancel();
            } else {
                rig.fake(1).vanish();
                rig.turn();
            }
            assert!(!is_watched());
        }
    }

    #[test]
    fn of_several_waiting_picks_only_the_last_opens() {
        let mut rig = Rig::new();
        let mut picks: Vec<_> = (0..4).map(|_| rig.pick(TargetKind::Region, BOTH)).collect();
        rig.fake(0).vanish();
        rig.fake(1).vanish();
        rig.turn();
        let mut last = picks.pop().expect("four picks");
        for choice in &mut picks {
            assert_eq!(choice.try_recv(), Ok(Choice::Cancelled));
        }
        assert!(unsent(&mut last));
        rig.live().finish(Choice::Cancelled);
        rig.fake(0).vanish();
        rig.fake(1).vanish();
        assert_eq!(last.try_recv(), Ok(Choice::Cancelled));
    }

    #[test]
    fn cancelling_reaches_a_pick_that_is_still_waiting() {
        let mut rig = Rig::new();
        let _first = rig.pick(TargetKind::Region, BOTH);
        let mut second = rig.pick(TargetKind::Monitor, &["DP-1"]);
        rig.host.cancel();
        assert_eq!(second.try_recv(), Ok(Choice::Cancelled));
        rig.fake(0).vanish();
        rig.fake(1).vanish();
        rig.turn();
        assert!(rig.host.waiting.is_none());
    }

    #[test]
    fn a_failed_surface_is_replaced_before_the_next_pick() {
        let mut rig = Rig::new();
        rig.host.warm();
        rig.fake(0).broken.store(true, Ordering::Relaxed);
        let _choice = rig.pick(TargetKind::Region, BOTH);
        assert!(rig.fake(0).closed.load(Ordering::Relaxed));
        assert!(!rig.fake(0).on_screen());
        assert!(rig.fake(1).on_screen() && rig.fake(2).on_screen());
    }

    #[test]
    fn every_retry_after_a_failure_is_answered() {
        let mut rig = Rig::new();
        for attempt in 0..3 {
            let mut choice = rig.pick(TargetKind::Region, &["DP-1"]);
            let fake = rig.fake(attempt);
            assert!(fake.on_screen());
            fake.broken.store(true, Ordering::Relaxed);
            rig.live().finish(Choice::Failed("no surface".into()));
            fake.vanish();
            assert_eq!(choice.try_recv(), Ok(Choice::Failed("no surface".into())));
            rig.turn();
        }
    }

    #[test]
    fn a_display_change_cancels_a_target_that_was_not_sent_yet() {
        let mut rig = Rig::new();
        let mut choice = rig.pick(TargetKind::Region, BOTH);
        rig.live().act(0, |s, _| s.key(Key::WholeOutput));
        rig.fake(0).vanish();
        rig.host.displays_changed();
        rig.fake(1).vanish();
        assert_eq!(choice.try_recv(), Ok(Choice::Cancelled));
    }

    #[test]
    fn a_display_change_does_not_hide_why_a_pick_failed() {
        let mut rig = Rig::new();
        let mut choice = rig.pick(TargetKind::Region, &["DP-1"]);
        rig.live().finish(Choice::Failed("no surface".into()));
        rig.host.displays_changed();
        rig.fake(0).vanish();
        assert_eq!(choice.try_recv(), Ok(Choice::Failed("no surface".into())));
    }

    #[test]
    fn unplugging_an_output_answers_the_pick_on_it() {
        let mut rig = Rig::new();
        let mut choice = rig.pick(TargetKind::Region, BOTH);
        lock(&rig.names).pop();
        rig.host.displays_changed();
        assert!(rig.fake(1).closed.load(Ordering::Relaxed));
        assert!(unsent(&mut choice));
        rig.fake(0).vanish();
        assert_eq!(choice.try_recv(), Ok(Choice::Cancelled));
    }
}
