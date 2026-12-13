// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Feature tips (coach-marks): which step shows, and when.
//!
//! The UI holds the anchors (`ui/munrel/molecules/tour.slint`); each app owns
//! its list of steps, its seen-set ([`TourLog`]) and a timer. On every tick a
//! window reads the anchors that answered the previous probe, shows the unseen
//! steps among them, and probes again. A step is eligible once its target stood
//! still for two probes, so nothing pops while a page slides in or scrolls.

use std::collections::HashMap;
use std::time::Duration;

/// How often each window is probed.
pub const TICK: Duration = Duration::from_millis(500);

/// What an app keeps about its tips.
pub trait TourLog {
    /// Not shown yet, and tips are switched on. False until the stored values
    /// are loaded.
    fn unseen(&self, id: &str) -> bool;
    /// A step came on screen.
    fn viewed(&self, id: String);
    /// « Skip »: the whole batch counts as seen.
    fn skipped(&self, ids: Vec<String>);
}

/// x, y, width, height in window coordinates.
pub type Rect = [f32; 4];

#[derive(Clone)]
pub struct Line {
    pub id: String,
    pub title: String,
    pub text: String,
}

/// One window's tour.
#[derive(Default)]
pub struct Watch {
    /// Height of the window's top chrome that hides scrolled content.
    pub top: f32,
    current: HashMap<String, Rect>,
    previous: HashMap<String, Rect>,
    pub batch: Vec<Line>,
    pub at: usize,
}

pub enum Change {
    Nothing,
    /// A batch starts, or the step on screen moved.
    Show {
        rect: Rect,
        opened: bool,
    },
    Close,
}

impl Watch {
    /// `top`: see [`Watch::top`].
    pub fn with_top(top: f32) -> Self {
        Self {
            top,
            ..Self::default()
        }
    }

    /// An anchor answered: keeps the part of its rectangle inside the window.
    pub fn report(&mut self, tips: &str, rect: Rect, window: [f32; 2]) {
        let [x, y, width, height] = rect;
        let (left, top) = (x.max(0.0), y.max(self.top));
        let right = (x + width).min(window[0]);
        let bottom = (y + height).min(window[1]);
        if width < 1.0
            || height < 1.0
            || right - left < width.min(24.0)
            || bottom - top < height.min(20.0)
        {
            return;
        }
        let visible = [left, top, right - left, bottom - top];
        // Several anchors may name one id (the rows of a list): the topmost,
        // then leftmost, one is the target.
        for id in tips.split_whitespace() {
            let held = self.current.get(id);
            if held.is_none_or(|old| (visible[1], visible[0]) < (old[1], old[0])) {
                self.current.insert(id.to_owned(), visible);
            }
        }
    }

    /// `free`: the window can take an overlay now; `open`: it shows one.
    pub fn tick(
        &mut self,
        playbook: &[Line],
        unseen: &dyn Fn(&str) -> bool,
        free: bool,
        open: bool,
    ) -> Change {
        let change = if let Some(line) = self.batch.get(self.at) {
            match self.current.get(&line.id) {
                Some(rect) => Change::Show {
                    rect: *rect,
                    opened: false,
                },
                None => {
                    self.batch.clear();
                    Change::Close
                }
            }
        } else if open {
            Change::Close
        } else if free {
            self.batch = playbook
                .iter()
                .filter(|line| unseen(&line.id))
                .filter(|line| {
                    self.current
                        .get(&line.id)
                        .is_some_and(|rect| self.previous.get(&line.id) == Some(rect))
                })
                .cloned()
                .collect();
            self.at = 0;
            match self
                .batch
                .first()
                .and_then(|line| self.current.get(&line.id))
            {
                Some(rect) => Change::Show {
                    rect: *rect,
                    opened: true,
                },
                None => Change::Nothing,
            }
        } else {
            Change::Nothing
        };
        self.previous = std::mem::take(&mut self.current);
        change
    }

    /// The window was hidden: nothing is on screen any more.
    pub fn reset(&mut self) {
        self.batch.clear();
        self.previous.clear();
        self.current.clear();
    }

    pub fn step(&self) -> Option<(Line, Rect)> {
        let line = self.batch.get(self.at)?;
        let rect = self.previous.get(&line.id)?;
        Some((line.clone(), *rect))
    }

    /// The next step still on screen; false = the batch is over.
    pub fn next_step(&mut self) -> bool {
        self.at += 1;
        while self
            .batch
            .get(self.at)
            .is_some_and(|line| !self.previous.contains_key(&line.id))
        {
            self.at += 1;
        }
        let more = self.at < self.batch.len();
        if !more {
            self.batch.clear();
        }
        more
    }

    pub fn back(&mut self) {
        let before = self.batch[..self.at.min(self.batch.len())]
            .iter()
            .rposition(|line| self.previous.contains_key(&line.id));
        if let Some(index) = before {
            self.at = index;
        }
    }

    /// « Passer »: every step of the batch counts as seen, not the ones of
    /// screens not visited yet.
    pub fn skip(&mut self) -> Vec<String> {
        self.batch.drain(..).map(|line| line.id).collect()
    }
}

/// Wires the tips of one window: a module `$module` with `wire(window, log)`
/// and `Handle::{tick, visible}`. `$import` brings `Tour`, `TourAnchors` and
/// `TourPlaybook` (each window has its own generated types); `$top` is the
/// chrome height hiding scrolled rows; `$free(window)` says an overlay may
/// open; `$opened` / `$closed` let the window mount its overlay.
#[macro_export]
macro_rules! window_tour {
    ($module:ident, $window:ty, { $import:item }, $top:expr, $free:expr, $opened:expr, $closed:expr) => {
        mod $module {
            use super::*;
            use std::cell::RefCell;
            use std::rc::Rc;

            use slint::{ComponentHandle as _, Model as _};
            use $crate::tour::{Change, Line, Rect, TourLog, Watch};
            $import

            fn playbook(window: &$window) -> Vec<Line> {
                let model = window.global::<TourPlaybook>().get_steps();
                model
                    .iter()
                    .map(|step| Line { id: step.id.to_string(), title: step.title.to_string(), text: step.text.to_string() })
                    .collect()
            }

            fn show(window: &$window, watch: &Watch, rect: Rect) {
                let Some((line, _)) = watch.step() else {
                    return;
                };
                let tour = window.global::<Tour>();
                tour.set_title(line.title.into());
                tour.set_text(line.text.into());
                tour.set_index(watch.at as i32);
                tour.set_count(watch.batch.len() as i32);
                place(window, rect);
            }

            fn place(window: &$window, rect: Rect) {
                let tour = window.global::<Tour>();
                tour.set_target_x(rect[0]);
                tour.set_target_y(rect[1]);
                tour.set_target_width(rect[2]);
                tour.set_target_height(rect[3]);
            }

            fn viewed(watch: &Watch, log: &dyn TourLog) {
                if let Some((line, _)) = watch.step() {
                    log.viewed(line.id);
                }
            }

            fn close(window: &$window) {
                window.global::<Tour>().set_open(false);
                let closed: fn(&$window) = $closed;
                closed(window);
            }

            pub(super) struct Handle {
                window: slint::Weak<$window>,
                watch: Rc<RefCell<Watch>>,
                log: Rc<dyn TourLog>,
            }

            impl Handle {
                #[allow(dead_code)] // for a host that only re-reads while a window shows
                pub(super) fn visible(&self) -> bool {
                    self.window.upgrade().is_some_and(|w| w.window().is_visible())
                }

                pub(super) fn tick(&self) {
                    let Some(window) = self.window.upgrade() else {
                        return;
                    };
                    let tour = window.global::<Tour>();
                    if !window.window().is_visible() {
                        let mut watch = self.watch.borrow_mut();
                        watch.reset();
                        if tour.get_open() {
                            close(&window);
                        }
                        return;
                    }
                    let free: fn(&$window) -> bool = $free;
                    let lines = playbook(&window);
                    let mut watch = self.watch.borrow_mut();
                    // Something else took the overlay's place: drop the batch.
                    if !watch.batch.is_empty() && !tour.get_open() {
                        watch.batch.clear();
                    }
                    match watch.tick(&lines, &|id| self.log.unseen(id), free(&window), tour.get_open()) {
                        Change::Nothing => {}
                        Change::Show { rect, opened: false } => place(&window, rect),
                        Change::Show { rect, opened: true } => {
                            show(&window, &watch, rect);
                            viewed(&watch, &*self.log);
                            tour.set_open(true);
                            let opened: fn(&$window) = $opened;
                            opened(&window);
                        }
                        Change::Close => close(&window),
                    }
                    drop(watch);
                    // Outside the borrow: the anchors answer through `report`.
                    let anchors = window.global::<TourAnchors>();
                    anchors.set_probe(anchors.get_probe().wrapping_add(1));
                }
            }

            pub(super) fn wire(window: &$window, log: Rc<dyn TourLog>) -> Handle {
                let watch = Rc::new(RefCell::new(Watch::with_top($top)));

                let weak = window.as_weak();
                let shared = watch.clone();
                window.global::<TourAnchors>().on_report(move |tips, x, y, width, height| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let raw = window.window();
                    let size = raw.size().to_logical(raw.scale_factor());
                    shared.borrow_mut().report(&tips, [x, y, width, height], [size.width, size.height]);
                });

                let weak = window.as_weak();
                let shared = watch.clone();
                let sink = log.clone();
                window.global::<Tour>().on_next(move || {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let mut watch = shared.borrow_mut();
                    if watch.next_step() {
                        if let Some((_, rect)) = watch.step() {
                            show(&window, &watch, rect);
                            viewed(&watch, &*sink);
                        }
                    } else {
                        window.global::<Tour>().set_open(false);
                    }
                });

                let weak = window.as_weak();
                let shared = watch.clone();
                window.global::<Tour>().on_back(move || {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let mut watch = shared.borrow_mut();
                    watch.back();
                    if let Some((_, rect)) = watch.step() {
                        show(&window, &watch, rect);
                    }
                });

                let weak = window.as_weak();
                let shared = watch.clone();
                let sink = log.clone();
                window.global::<Tour>().on_skip(move || {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let ids = shared.borrow_mut().skip();
                    sink.skipped(ids);
                    window.global::<Tour>().set_open(false);
                });

                Handle { window: window.as_weak(), watch, log }
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str) -> Line {
        Line {
            id: id.to_owned(),
            title: String::new(),
            text: String::new(),
        }
    }

    #[test]
    fn opens_once_the_target_is_still_on_the_topmost_anchor() {
        let playbook = [line("a")];
        let mut watch = Watch::default();
        for round in 0..2 {
            watch.report("a", [0.0, 80.0, 100.0, 30.0], [500.0, 500.0]);
            watch.report("a", [0.0, 40.0, 100.0, 30.0], [500.0, 500.0]);
            let change = watch.tick(&playbook, &|_| true, true, false);
            assert_eq!(
                matches!(change, Change::Show { opened: true, .. }),
                round == 1
            );
        }
        assert_eq!(watch.step().map(|(_, rect)| rect[1]), Some(40.0));
    }
}
