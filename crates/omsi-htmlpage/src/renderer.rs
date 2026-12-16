//! [`EngineRenderer`]: a page on a thread of its own behind the [`HtmlRenderer`] trait.
//!
//! The scripts run in Boa, whose context is not `Send`, so the page (`PageCore`) lives on a
//! worker thread. Hot renderer methods only update a shared mailbox; they never wait for it.

use super::*;
use crate::page::PageCore;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

#[cfg(test)]
type Job = Box<dyn FnOnce(&mut PageCore) + Send>;
type ApiValue = omsi_sim::vehicle_api::ApiValue;

const MAX_POINTER_EVENTS: usize = 64;

#[derive(Default)]
struct Outputs {
    events: Vec<(String, f32)>,
    triggers: Vec<String>,
    requests: Vec<omsi_sim::htmltex::HtmlRequest>,
    departure_wants: Vec<String>,
    frame: Option<Vec<u8>>,
}

#[derive(Default)]
struct Mailbox {
    vars: Option<(Vec<(String, f32)>, Vec<(String, String)>)>,
    vehicle: Option<ApiValue>,
    env: Option<ApiValue>,
    depot: Option<ApiValue>,
    departures: Option<ApiValue>,
    asset_dirs: Option<Vec<std::path::PathBuf>>,
    pointers: VecDeque<(f32, f32, PointerKind)>,
    outputs: Outputs,
    started: bool,
    stopped: bool,
    #[cfg(test)]
    barriers: VecDeque<mpsc::Sender<()>>,
    #[cfg(test)]
    jobs: VecDeque<Job>,
}

type Shared = Arc<(Mutex<Mailbox>, Condvar)>;

fn merge_vars(
    slot: &mut Option<(Vec<(String, f32)>, Vec<(String, String)>)>,
    num: &[(String, f32)],
    strs: &[(String, String)],
) {
    let (pending_num, pending_strs) = slot.get_or_insert_with(|| (Vec::new(), Vec::new()));
    for (name, value) in num {
        if let Some((_, pending)) = pending_num.iter_mut().find(|(key, _)| key == name) {
            *pending = *value;
        } else {
            pending_num.push((name.clone(), *value));
        }
    }
    for (name, value) in strs {
        if let Some((_, pending)) = pending_strs.iter_mut().find(|(key, _)| key == name) {
            *pending = value.clone();
        } else {
            pending_strs.push((name.clone(), value.clone()));
        }
    }
}

fn publish(core: &mut PageCore, shared: &Shared) {
    let mut state = core.st.borrow_mut();
    if let Ok(mut mailbox) = shared.0.lock() {
        mailbox.outputs.events.append(&mut state.events);
        mailbox.outputs.triggers.append(&mut state.triggers);
        mailbox.outputs.requests.append(&mut state.requests);
        mailbox
            .outputs
            .departure_wants
            .append(&mut state.departure_wants);
    }
    drop(state);
    let generation = core.st.borrow().dom.generation;
    if core.dirty || generation != core.rendered_gen {
        core.dirty = false;
        let frame = core.render();
        core.rendered_gen = core.st.borrow().dom.generation;
        if let Ok(mut mailbox) = shared.0.lock() {
            mailbox.outputs.frame = Some(frame);
        }
    }
}

fn dispatch_pointer(core: &mut PageCore, x: f32, y: f32, kind: PointerKind) {
    core.clock();
    let node = core.st.borrow_mut().hit_node(x, y);
    match kind {
        PointerKind::Down => {
            core.pressed = true;
            core.dispatch(node, "pointerdown", x, y);
            core.dispatch(node, "mousedown", x, y);
        }
        PointerKind::Up => {
            core.dispatch(node, "pointerup", x, y);
            core.dispatch(node, "mouseup", x, y);
            if std::mem::take(&mut core.pressed) {
                core.dispatch(node, "click", x, y);
            }
        }
        PointerKind::Move => core.dispatch(node, "mousemove", x, y),
    }
}

/// The engine as an [`HtmlRenderer`].
pub struct EngineRenderer {
    shared: Shared,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl EngineRenderer {
    pub fn new(width: u32, height: u32, html: &str) -> EngineRenderer {
        EngineRenderer::with_api(width, height, html, omsi_sim::htmltex::PageApi::Vehicle)
    }

    /// A page whose `window.omsi` is the one of `api` (see [`omsi_sim::htmltex::PageApi`]).
    pub fn with_api(
        width: u32,
        height: u32,
        html: &str,
        api: omsi_sim::htmltex::PageApi,
    ) -> EngineRenderer {
        let shared = Arc::new((Mutex::new(Mailbox::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let html = html.to_string();
        let worker = std::thread::Builder::new()
            .name("html page".into())
            .stack_size(32 << 20)
            .spawn(move || {
                let mut core = PageCore::new(width, height, &html, api);
                let _ = ready_tx.send(());
                loop {
                    let (mailbox, cv) = (&worker_shared.0, &worker_shared.1);
                    let mut guard = match mailbox.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    while !guard.stopped
                        && guard.vars.is_none()
                        && guard.vehicle.is_none()
                        && guard.env.is_none()
                        && guard.depot.is_none()
                        && guard.departures.is_none()
                        && guard.asset_dirs.is_none()
                        && guard.pointers.is_empty()
                        && {
                            #[cfg(test)]
                            {
                                guard.jobs.is_empty() && guard.barriers.is_empty()
                            }
                            #[cfg(not(test))]
                            {
                                true
                            }
                        }
                    {
                        let (g, timeout) = match cv.wait_timeout(guard, Duration::from_millis(16)) {
                            Ok(v) => v,
                            Err(_) => return,
                        };
                        guard = g;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                    if guard.stopped {
                        break;
                    }
                    let vars = guard.vars.take();
                    let vehicle = guard.vehicle.take();
                    let env = guard.env.take();
                    let depot = guard.depot.take();
                    let departures = guard.departures.take();
                    let dirs = guard.asset_dirs.take();
                    let start_page = guard.started;
                    let pointers = std::mem::take(&mut guard.pointers);
                    #[cfg(test)]
                    let input_tick = vars.is_some()
                        || vehicle.is_some()
                        || env.is_some()
                        || depot.is_some()
                        || departures.is_some()
                        || dirs.is_some()
                        || !pointers.is_empty();
                    #[cfg(test)]
                    let jobs = std::mem::take(&mut guard.jobs);
                    #[cfg(test)]
                    let barriers = std::mem::take(&mut guard.barriers);
                    #[cfg(test)]
                    let should_tick = input_tick || (jobs.is_empty() && barriers.is_empty());
                    #[cfg(not(test))]
                    let should_tick = true;
                    drop(guard);
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if let Some(dirs) = dirs {
                            let mut st = core.st.borrow_mut();
                            st.imgs = Arc::new(ImageStore::new(dirs.clone()));
                            st.dirs = dirs;
                            st.cache = None;
                            core.dirty = true;
                        }
                        if start_page && !core.started {
                            core.start();
                            core.dirty = true;
                        }
                        if vars.is_some()
                            || vehicle.is_some()
                            || env.is_some()
                            || depot.is_some()
                            || departures.is_some()
                            || !pointers.is_empty()
                        {
                            if !core.started {
                                core.start();
                                core.dirty = true;
                            }
                        }
                        if let Some(api) = depot {
                            core.omsi_set("depot", &api);
                        }
                        if let Some(api) = env {
                            if matches!(api, ApiValue::Map(_)) {
                                core.omsi_merge(&api);
                            }
                        }
                        if let Some(api) = vehicle {
                            core.omsi_set("vehicle", &api);
                        }
                        if let Some(api) = departures {
                            core.omsi_set("departures", &api);
                        }
                        if let Some((num, strs)) = vars {
                            core.clock();
                            core.set_vars(&num, &strs);
                        }
                        for (x, y, kind) in pointers {
                            dispatch_pointer(&mut core, x, y, kind);
                        }
                        if should_tick && core.started {
                            core.clock();
                            if core.run_timers() {
                                core.dirty = true;
                            }
                        }
                        #[cfg(test)]
                        for job in jobs {
                            job(&mut core);
                        }
                    }));
                    if result.is_err() {
                        log::warn!("htmltexture: the page stopped after an internal error");
                        if let Ok(mut m) = worker_shared.0.lock() {
                            m.stopped = true;
                        }
                        break;
                    }
                    publish(&mut core, &worker_shared);
                    #[cfg(test)]
                    for barrier in barriers {
                        let _ = barrier.send(());
                    }
                }
            })
            .ok();
        let ready = worker.is_some() && ready_rx.recv().is_ok();
        if !ready {
            if let Ok(mut m) = shared.0.lock() {
                m.stopped = true;
            }
        }
        EngineRenderer { shared, worker }
    }

    fn notify(&self) {
        self.shared.1.notify_one();
    }

    #[cfg(test)]
    fn set_started(&self) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
        }
    }

    #[cfg(test)]
    pub(super) fn send(&self, f: impl FnOnce(&mut PageCore) + Send + 'static) {
        self.set_started();
        if let Ok(mut m) = self.shared.0.lock() {
            m.jobs.push_back(Box::new(move |c| {
                c.start();
                f(c);
            }));
        }
        self.notify();
    }

    #[cfg(test)]
    pub(super) fn poll_frame_unflushed(&self) -> Option<Vec<u8>> {
        self.take_output(|o| o.frame.take())
    }

    #[cfg(test)]
    pub(super) fn poll_frame(&mut self) -> Option<Vec<u8>> {
        self.set_started();
        self.notify();
        self.flush_outbox();
        self.poll_frame_unflushed()
    }

    #[cfg(test)]
    pub(super) fn flush_outbox(&self) {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            m.barriers.push_back(tx);
        }
        self.notify();
        let _ = rx.recv();
    }

    fn queue_vars(&self, num: &[(String, f32)], strs: &[(String, String)]) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            merge_vars(&mut m.vars, num, strs);
        }
        self.notify();
    }

    fn take_output<T>(&self, take: impl FnOnce(&mut Outputs) -> T) -> T
    where
        T: Default,
    {
        self.shared
            .0
            .lock()
            .map(|mut m| take(&mut m.outputs))
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn set_now(&self, t: f64) {
        self.sync(move |c| c.st.borrow_mut().now = t);
    }
    #[cfg(test)]
    pub(crate) fn advance_now(&self, dt: f64) {
        self.sync(move |c| c.st.borrow_mut().now += dt);
    }
    #[cfg(test)]
    pub(crate) fn render(&self) -> Vec<u8> {
        self.sync(|c| c.render()).unwrap_or_default()
    }
    #[cfg(test)]
    pub(crate) fn run_timers(&self) -> bool {
        self.sync(|c| c.run_timers()).unwrap_or(false)
    }
    #[cfg(test)]
    pub(crate) fn run_js(&self, src: &str) -> Result<(), String> {
        let src = src.to_string();
        self.sync(move |c| c.eval(&src))
            .unwrap_or_else(|| Err("page stopped".into()))
    }
    #[cfg(test)]
    pub(crate) fn hit_node(&self, x: f32, y: f32) -> usize {
        self.sync(move |c| c.st.borrow_mut().hit_node(x, y))
            .unwrap_or(0)
    }
    #[cfg(test)]
    pub(crate) fn by_id(&self, id: &str) -> Option<usize> {
        let id = id.to_string();
        self.sync(move |c| c.st.borrow().dom.by_id(&id)).flatten()
    }
    #[cfg(test)]
    pub(crate) fn parent_of(&self, n: usize) -> Option<usize> {
        self.sync(move |c| c.st.borrow().dom.nodes[n].parent)
            .flatten()
    }
    #[cfg(test)]
    pub(crate) fn text_of(&self, id: &str) -> Option<String> {
        let id = id.to_string();
        self.sync(move |c| {
            let st = c.st.borrow();
            st.dom.by_id(&id).map(|i| st.dom.text_of(i))
        })
        .flatten()
    }

    #[cfg(test)]
    fn sync<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut PageCore) -> R + Send + 'static,
    ) -> Option<R> {
        self.set_started();
        let (tx, rx) = mpsc::channel();
        if let Ok(mut m) = self.shared.0.lock() {
            m.jobs.push_back(Box::new(move |c| {
                let _ = tx.send(f(c));
            }));
        } else {
            return None;
        }
        self.notify();
        rx.recv().ok()
    }
}

impl Drop for EngineRenderer {
    fn drop(&mut self) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.stopped = true;
        }
        self.notify();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl HtmlRenderer for EngineRenderer {
    fn set_vars(&mut self, num: &[(String, f32)], strs: &[(String, String)]) {
        self.queue_vars(num, strs);
    }
    fn set_vehicle(&mut self, api: &ApiValue) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            m.vehicle = Some(api.clone());
        }
        self.notify();
    }
    fn set_env(&mut self, api: &ApiValue) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            m.env = Some(api.clone());
        }
        self.notify();
    }
    fn pointer(&mut self, x: f32, y: f32, kind: PointerKind) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            if m.pointers.len() == MAX_POINTER_EVENTS {
                m.pointers.pop_front();
            }
            m.pointers.push_back((x, y, kind));
        }
        self.notify();
    }
    fn poll_frame(&mut self) -> Option<Vec<u8>> {
        let mut wake = false;
        let frame = self
            .shared
            .0
            .lock()
            .map(|mut m| {
                if !m.started {
                    m.started = true;
                    wake = true;
                }
                m.outputs.frame.take()
            })
            .unwrap_or_default();
        if wake {
            self.notify();
        }
        frame
    }
    fn take_events(&mut self) -> Vec<(String, f32)> {
        #[cfg(test)]
        self.flush_outbox();
        self.take_output(|o| std::mem::take(&mut o.events))
    }
    fn take_triggers(&mut self) -> Vec<String> {
        #[cfg(test)]
        self.flush_outbox();
        self.take_output(|o| std::mem::take(&mut o.triggers))
    }
    fn set_asset_dirs(&mut self, dirs: Vec<std::path::PathBuf>) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.asset_dirs = Some(dirs);
        }
        self.notify();
    }
    fn set_depot(&mut self, api: &ApiValue) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            m.depot = Some(api.clone());
        }
        self.notify();
    }
    fn take_requests(&mut self) -> Vec<omsi_sim::htmltex::HtmlRequest> {
        #[cfg(test)]
        self.flush_outbox();
        self.take_output(|o| std::mem::take(&mut o.requests))
    }
    fn set_departures(&mut self, api: &ApiValue) {
        if let Ok(mut m) = self.shared.0.lock() {
            m.started = true;
            m.departures = Some(api.clone());
        }
        self.notify();
    }
    fn take_departure_wants(&mut self) -> Vec<String> {
        #[cfg(test)]
        self.flush_outbox();
        self.take_output(|o| std::mem::take(&mut o.departure_wants))
    }
}
