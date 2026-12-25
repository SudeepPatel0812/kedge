//! The main window: Containers (the yard, the list, a detail panel with
//! logs, a command box and details), Stacks and Images.

mod registry;
mod run_dialog;
mod stacks;

use crate::api::{Client, shell_split};
use crate::model::*;
use crate::theme::*;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{ActiveTheme, Disableable, Sizable};
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use registry::LoginForm;
use run_dialog::RunForm;
use stacks::StacksState;

const LOG_LIMIT: usize = 256 * 1024;
/// Width of the detail panel when it sits beside the container list.
const PANEL_W: f32 = 540.0;
/// The list's fixed columns: name, status, memory, actions and row padding.
const LIST_MIN_W: f32 = 210.0 + 200.0 + 150.0 + 150.0 + 20.0;

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Containers,
    Stacks,
    Images,
}

#[derive(Clone, Copy, PartialEq)]
enum PanelTab {
    Logs,
    Exec,
    Details,
}

#[derive(Clone, Copy)]
enum LineKind {
    Command,
    Out,
    Err,
    Note,
}

/// Which optional columns fit in the space the list has.
#[derive(Clone, Copy)]
struct Cols {
    image: bool,
    command: bool,
    cpu: bool,
    network: bool,
}

impl Cols {
    /// Fixed columns (name, status, memory, actions) always show; the rest
    /// are added in order of usefulness while they still fit.
    fn for_width(w: f32) -> Self {
        let mut free = w - LIST_MIN_W;
        let mut take = |need: f32| {
            let fits = free >= need;
            if fits {
                free -= need;
            }
            fits
        };
        let image = take(170.0);
        let network = take(140.0);
        let cpu = take(64.0);
        let command = take(200.0);
        Cols { image, command, cpu, network }
    }
}

struct Toast {
    id: usize,
    text: SharedString,
    bad: bool,
}

pub struct KedgeApp {
    client: Option<Client>,
    conn_error: Option<String>,
    snap: Option<Snapshot>,
    page: Page,
    show_stopped: bool,
    selected: Option<String>,
    tab: PanelTab,
    logs: String,
    log_offset: i64,
    logs_available: bool,
    log_scroll: ScrollHandle,
    exec_scroll: ScrollHandle,
    exec_input: Entity<InputState>,
    exec_lines: Vec<(SharedString, LineKind)>,
    exec_busy: bool,
    pull_input: Entity<InputState>,
    pull_status: Option<(String, bool)>,
    pulling: bool,
    cpu_prev: HashMap<String, (u64, Instant)>,
    cpu_pct: HashMap<String, f64>,
    busy: HashMap<String, &'static str>,
    /// A destructive button that was pressed once and now asks to confirm.
    confirm: Option<(String, Instant)>,
    toasts: Vec<Toast>,
    next_toast: usize,
    run: RunForm,
    stacks: StacksState,
    login: LoginForm,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl KedgeApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let exec_input = cx.new(|cx| InputState::new(window, cx).placeholder("ps aux"));
        let pull_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Image to pull, e.g. alpine or nginx:1.27"));
        let subscriptions = vec![
            cx.subscribe_in(&exec_input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.run_exec(window, cx);
                }
            }),
            cx.subscribe_in(&pull_input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.pull(window, cx);
                }
            }),
        ];
        let run = RunForm::new(window, cx);
        let stacks = StacksState::new(window, cx);
        let login = LoginForm::new(window, cx);
        let mut app = Self {
            client: None,
            conn_error: None,
            snap: None,
            page: Page::Containers,
            show_stopped: true,
            selected: None,
            tab: PanelTab::Logs,
            logs: String::new(),
            log_offset: -1,
            logs_available: true,
            log_scroll: ScrollHandle::new(),
            exec_scroll: ScrollHandle::new(),
            exec_input,
            exec_lines: Vec::new(),
            exec_busy: false,
            pull_input,
            pull_status: None,
            pulling: false,
            cpu_prev: HashMap::new(),
            cpu_pct: HashMap::new(),
            busy: HashMap::new(),
            confirm: None,
            toasts: Vec::new(),
            next_toast: 0,
            run,
            stacks,
            login,
            _tasks: Vec::new(),
            _subscriptions: subscriptions,
        };
        app.start_polling(cx);
        app
    }

    // -- talking to kedge -------------------------------------------------

    /// One loop for everything live: (re)connect, refresh the snapshot every
    /// two seconds and follow the selected container's log every second.
    fn start_polling(&mut self, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            let mut tick: u64 = 0;
            loop {
                let Ok(client) = this.update(cx, |a, _| a.client.clone()) else { return };
                let Some(client) = client else {
                    let res = cx.background_executor().spawn(async { Client::connect() }).await;
                    let connected = res.is_ok();
                    let alive = this.update(cx, |a, cx| {
                        match res {
                            Ok(c) => {
                                a.client = Some(c);
                                a.conn_error = None;
                            }
                            Err(e) => a.conn_error = Some(format!("{e:#}")),
                        }
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                    if !connected {
                        cx.background_executor().timer(Duration::from_secs(3)).await;
                    }
                    continue;
                };

                if tick % 2 == 0 {
                    let c = client.clone();
                    let res = cx.background_executor().spawn(async move { c.state() }).await;
                    let alive = this.update(cx, |a, cx| {
                        if a.page == Page::Stacks && tick % 4 == 0 {
                            a.load_stacks(cx);
                        }
                        match res {
                            Ok(s) => a.apply_snapshot(s),
                            Err(e) => {
                                a.conn_error = Some(format!("{e:#}"));
                                a.client = None; // rediscover (the UI service may have restarted)
                            }
                        }
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }

                let target = this.update(cx, |a, _| a.selected.clone().map(|id| (id, a.log_offset)));
                if let Ok(Some((id, offset))) = target {
                    let c = client.clone();
                    let path = format!("containers/{id}/logs?offset={offset}");
                    let res = cx.background_executor().spawn(async move { c.get::<Logs>(&path) }).await;
                    let _ = this.update(cx, |a, cx| {
                        if a.selected.as_deref() == Some(id.as_str()) {
                            if let Ok(logs) = res {
                                a.apply_logs(logs);
                                cx.notify();
                            }
                        }
                    });
                }

                tick += 1;
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        });
        self._tasks.push(task);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { client.state() }).await;
            let _ = this.update(cx, |a, cx| {
                if let Ok(s) = res {
                    a.apply_snapshot(s);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn apply_snapshot(&mut self, snap: Snapshot) {
        let now = Instant::now();
        for c in &snap.containers {
            match c.stats.as_ref().and_then(|s| s.cpu_ns) {
                Some(ns) => {
                    if let Some((prev, at)) = self.cpu_prev.get(&c.id) {
                        let secs = now.duration_since(*at).as_secs_f64();
                        if secs > 0.0 {
                            let pct = ns.saturating_sub(*prev) as f64 / (secs * 1e9) * 100.0;
                            self.cpu_pct.insert(c.id.clone(), pct.max(0.0));
                        }
                    }
                    self.cpu_prev.insert(c.id.clone(), (ns, now));
                }
                None => {
                    self.cpu_prev.remove(&c.id);
                    self.cpu_pct.remove(&c.id);
                }
            }
        }
        if let Some(sel) = &self.selected {
            if !snap.containers.iter().any(|c| &c.id == sel) {
                self.selected = None;
            }
        }
        self.conn_error = None;
        self.snap = Some(snap);
    }

    fn apply_logs(&mut self, logs: Logs) {
        if !logs.available {
            self.logs_available = false;
            return;
        }
        self.logs_available = true;
        if logs.reset {
            self.logs = "… older output moved to the rotated log files\n".into();
        }
        if self.log_offset < 0 {
            self.logs.clear();
            if logs.truncated {
                self.logs.push_str("… showing the most recent output\n");
            }
        }
        if !logs.data.is_empty() {
            self.logs.push_str(&logs.data);
            if self.logs.len() > LOG_LIMIT {
                let cut = self.logs.len() - LOG_LIMIT;
                let cut = (cut..self.logs.len()).find(|i| self.logs.is_char_boundary(*i)).unwrap_or(cut);
                self.logs.drain(..cut);
            }
            self.log_scroll.scroll_to_bottom();
        }
        self.log_offset = logs.offset as i64;
    }

    fn toast(&mut self, text: impl Into<SharedString>, bad: bool, cx: &mut Context<Self>) {
        let id = self.next_toast;
        self.next_toast += 1;
        self.toasts.push(Toast { id, text: text.into(), bad });
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(if bad { 7 } else { 4 })).await;
            let _ = this.update(cx, |a, cx| {
                a.toasts.retain(|t| t.id != id);
                cx.notify();
            });
        })
        .detach();
    }

    fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.selected.as_deref() != Some(id) {
            self.selected = Some(id.to_string());
            self.tab = PanelTab::Logs; // opening a container always starts on its logs
            self.logs.clear();
            self.log_offset = -1;
            self.logs_available = true;
            self.exec_lines.clear();
        }
        cx.notify();
    }

    /// Destructive actions take two clicks: the first arms the button.
    fn confirmed(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        if let Some((k, at)) = &self.confirm {
            if k == key && at.elapsed() < Duration::from_secs(4) {
                self.confirm = None;
                return true;
            }
        }
        self.confirm = Some((key.to_string(), Instant::now()));
        let key = key.to_string();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |a, cx| {
                if a.confirm.as_ref().is_some_and(|(k, _)| *k == key) {
                    a.confirm = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
        false
    }

    fn arming(&self, key: &str) -> bool {
        self.confirm.as_ref().is_some_and(|(k, at)| k == key && at.elapsed() < Duration::from_secs(4))
    }

    fn act(&mut self, id: String, action: &'static str, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        let name = self
            .snap
            .as_ref()
            .and_then(|s| s.containers.iter().find(|c| c.id == id))
            .map(|c| c.name.clone())
            .unwrap_or_else(|| id[..12.min(id.len())].to_string());
        if action == "remove" && !self.confirmed(&format!("rm:{id}"), cx) {
            return;
        }
        let (doing, done) = match action {
            "stop" => ("Stopping", "Stopped"),
            "start" => ("Starting", "Started"),
            "restart" => ("Restarting", "Restarted"),
            _ => ("Removing", "Removed"),
        };
        self.busy.insert(id.clone(), action);
        self.toast(format!("{doing} {name}…"), false, cx);
        cx.spawn(async move |this, cx| {
            let path = format!("containers/{id}/{action}");
            let res = cx.background_executor().spawn(async move { client.post(&path, json!({})) }).await;
            let _ = this.update(cx, |a, cx| {
                a.busy.remove(&id);
                match res {
                    Ok(_) => a.toast(format!("{done} {name}"), false, cx),
                    Err(e) => a.toast(format!("{e:#}"), true, cx),
                }
                if action == "remove" && a.selected.as_deref() == Some(id.as_str()) {
                    a.selected = None;
                }
                a.refresh(cx);
            });
        })
        .detach();
    }

    fn run_exec(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(client), Some(id)) = (self.client.clone(), self.selected.clone()) else { return };
        if self.exec_busy {
            return;
        }
        let text = self.exec_input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let cmd = match shell_split(&text) {
            Ok(c) => c,
            Err(e) => {
                self.exec_lines.push((e.to_string().into(), LineKind::Err));
                cx.notify();
                return;
            }
        };
        self.exec_lines.push((format!("$ {text}").into(), LineKind::Command));
        self.exec_busy = true;
        self.exec_input.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let path = format!("containers/{id}/exec");
            let res = cx.background_executor().spawn(async move { client.post(&path, json!({ "cmd": cmd })) }).await;
            let _ = this.update(cx, |a, cx| {
                a.exec_busy = false;
                match res {
                    Ok(r) => {
                        for (key, kind) in [("stdout", LineKind::Out), ("stderr", LineKind::Err)] {
                            let s = r[key].as_str().unwrap_or("").trim_end();
                            if !s.is_empty() {
                                a.exec_lines.push((s.to_string().into(), kind));
                            }
                        }
                        let code = r["code"].as_i64().unwrap_or(-1);
                        a.exec_lines.push((format!("exited with code {code}").into(), LineKind::Note));
                    }
                    Err(e) => a.exec_lines.push((format!("{e:#}").into(), LineKind::Err)),
                }
                a.exec_scroll.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    /// Follow a long request (pull, run, deploy): poll for its latest output
    /// line until the returned task is dropped. The request carries the job id.
    fn track_job(&self, client: &Client, on_line: fn(&mut Self, String), cx: &mut Context<Self>) -> (String, Task<()>) {
        let job = format!("{:x}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        let (client, path) = (client.clone(), format!("progress/{job}"));
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let (c, p) = (client.clone(), path.clone());
                let res = cx.background_executor().spawn(async move { c.get::<serde_json::Value>(&p) }).await;
                let Some(line) = res.ok().and_then(|v| v["line"].as_str().map(str::to_string)) else { continue };
                let alive = this.update(cx, |a, cx| {
                    on_line(a, line);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        (job, task)
    }

    fn pull(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        let name = self.pull_input.read(cx).value().trim().to_string();
        if name.is_empty() || self.pulling {
            return;
        }
        self.pulling = true;
        self.pull_status = Some((format!("Pulling {name}. Large images can take a minute."), false));
        cx.notify();
        let (job, progress) = self.track_job(&client, |a, line| a.pull_status = Some((line, false)), cx);
        cx.spawn(async move |this, cx| {
            let body = json!({ "image": name, "job": job });
            let res = cx.background_executor().spawn(async move { client.post("images/pull", body) }).await;
            drop(progress);
            let _ = this.update(cx, |a, cx| {
                a.pulling = false;
                match res {
                    Ok(_) => {
                        a.pull_status = Some((format!("Pulled {name}."), false));
                        a.toast(format!("Pulled {name}"), false, cx);
                    }
                    Err(e) => a.pull_status = Some((format!("{e:#}"), true)),
                }
                a.refresh(cx);
            });
        })
        .detach();
    }

    fn remove_image(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        if !self.confirmed(&format!("rmi:{name}"), cx) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let image = name.clone();
            let res = cx.background_executor().spawn(async move { client.post("images/remove", json!({ "image": image })) }).await;
            let _ = this.update(cx, |a, cx| {
                match res {
                    Ok(_) => a.toast(format!("Removed {name}"), false, cx),
                    Err(e) => a.toast(format!("{e:#}"), true, cx),
                }
                a.refresh(cx);
            });
        })
        .detach();
    }

    // -- rendering ---------------------------------------------------------------

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let nav = |label: &'static str, page: Page, active: bool| {
            div()
                .id(label)
                .px_3()
                .py_1()
                .rounded(px(4.))
                .cursor_pointer()
                .text_color(c(if active { FOG } else { MIST }))
                .font_weight(FontWeight::SEMIBOLD)
                .when(active, |d| d.bg(c(HULL)))
                .hover(|s| s.text_color(c(FOG)))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.page = page;
                    if page == Page::Stacks {
                        this.load_stacks(cx);
                    }
                    cx.notify();
                }))
        };
        div()
            .flex()
            .items_center()
            .gap_6()
            .px(px(28.))
            .py(px(12.))
            .border_b_1()
            .border_color(c(RIB))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(container_icon(px(28.), px(20.)))
                    .child(div().text_2xl().font_weight(FontWeight::BOLD).child("kedge")),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(nav("Containers", Page::Containers, self.page == Page::Containers))
                    .child(nav("Stacks", Page::Stacks, self.page == Page::Stacks))
                    .child(nav("Images", Page::Images, self.page == Page::Images)),
            )
            .child(div().flex_1())
            .child(
                Button::new("open-run")
                    .label("Run a container")
                    .primary()
                    .disabled(self.client.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.open_run(None, window, cx))),
            )
    }

    fn yard(&self, snap: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let running: Vec<&Container> = snap.containers.iter().filter(|c| c.running()).collect();
        let used: u64 = running.iter().filter_map(|c| c.mem()).sum();
        let overhead: u64 = running.iter().filter_map(|c| c.shim_pss).sum();
        let title = match running.len() {
            0 => "Nothing running".to_string(),
            1 => "1 container running".to_string(),
            n => format!("{n} containers running"),
        };
        let summary = if running.is_empty() {
            "Containers you start appear here, each drawn as a box sized by the memory it uses.".to_string()
        } else {
            format!(
                "Together they use {} of memory. kedge uses {} to watch them, shown as the striped sliver, and runs no background service.",
                bytes(Some(used)),
                bytes(Some(overhead))
            )
        };

        let stack = if running.is_empty() {
            div()
                .h(px(64.))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(c(RIB))
                .rounded(px(4.))
                .text_color(c(MIST))
                .child("No containers running")
                .into_any_element()
        } else {
            let total = running.iter().map(|c| c.mem().unwrap_or(0).max(used / 100).max(1)).sum::<u64>() as f32;
            let boxes = running.iter().map(|ct| {
                let share = ct.mem().unwrap_or(0).max(used / 100).max(1) as f32;
                let ribs = ((share / total) * 110.0).clamp(3.0, 60.0) as usize;
                let id = ct.id.clone();
                let mut b = div()
                    .id(SharedString::from(format!("box-{}", ct.id)))
                    .relative()
                    .min_w(px(36.))
                    .h_full()
                    .flex_basis(px(0.))
                    .rounded(px(2.))
                    .bg(c(paint(&ct.id)))
                    .overflow_hidden()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx)))
                    // corrugated steel
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .justify_around()
                            .children((0..ribs).map(|_| div().w(px(2.)).h_full().bg(black().opacity(0.16)))),
                    )
                    .child(div().absolute().top_0().left_0().right_0().h(px(3.)).bg(white().opacity(0.12)))
                    .child(div().absolute().bottom_0().left_0().right_0().h(px(3.)).bg(black().opacity(0.25)))
                    // the label sits in normal flow, at the bottom, over the ribs
                    .flex()
                    .flex_col()
                    .justify_end()
                    .px(px(8.))
                    .pb(px(6.))
                    .text_color(white())
                    .child(div().relative().w_full().font_weight(FontWeight::SEMIBOLD).truncate().child(ct.name.clone()))
                    .child(div().relative().w_full().text_xs().truncate().child(bytes(ct.mem())));
                b.style().flex_grow = Some(share);
                b
            });
            div()
                .flex()
                .gap(px(3.))
                .h(px(64.))
                .children(boxes)
                .child(
                    // kedge's own footprint, in hazard stripes
                    div()
                        .w(px(10.))
                        .flex_shrink_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .children((0..8).map(|i| div().flex_1().bg(c(if i % 2 == 0 { HAZARD } else { DECK })))),
                )
                .into_any_element()
        };

        div()
            .pt(px(28.))
            .pb(px(22.))
            .child(div().text_3xl().font_weight(FontWeight::SEMIBOLD).mb_1().child(title))
            .child(div().text_color(c(MIST)).mb_4().max_w(px(720.)).child(summary))
            .child(stack)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_between()
                    .gap_x_4()
                    .mt_1()
                    .text_xs()
                    .text_color(c(MIST))
                    .child(format!("Containers: {}", bytes(Some(used))))
                    .child(match snap.host.mem_total {
                        Some(t) => format!("This machine has {} of memory", bytes(Some(t))),
                        None => String::new(),
                    }),
            )
    }

    fn containers_view(&self, snap: &Snapshot, cols: Cols, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let list: Vec<&Container> =
            snap.containers.iter().filter(|c| self.show_stopped || c.live()).collect();
        let head = |label: &'static str, w: Option<f32>| {
            let d = div().whitespace_nowrap().overflow_hidden().child(label);
            match w {
                Some(w) => d.w(px(w)).flex_shrink_0(),
                None => d.flex_1().min_w_0(),
            }
        };
        let rows: Vec<_> = list.into_iter().enumerate().map(|(ix, ct)| self.container_row(ix, ct, snap.now, cols, cx)).collect();
        div()
            .child(self.yard(snap, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .mt_2()
                    .mb_2()
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).flex_1().child("Containers"))
                    .child(
                        Checkbox::new("show-stopped")
                            .label("Show stopped containers")
                            .checked(self.show_stopped)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.show_stopped = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .px(px(10.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(c(RIB))
                    .text_xs()
                    .text_color(c(MIST))
                    .child(head("Name", Some(210.)))
                    .when(cols.image, |d| d.child(head("Image", Some(170.))))
                    .when(cols.command, |d| d.child(head("Command", None)))
                    .when(!cols.command, |d| d.child(div().flex_1()))
                    .child(head("Status", Some(200.)))
                    .child(head("Memory", Some(150.)))
                    .when(cols.cpu, |d| d.child(head("CPU", Some(64.))))
                    .when(cols.network, |d| d.child(head("Network", Some(140.))))
                    .child(div().w(px(150.)).flex_shrink_0()),
            )
            .children(rows)
            .when(snap.containers.is_empty(), |d| {
                d.child(
                    div()
                        .py_8()
                        .text_color(c(MIST))
                        .child("No containers yet. Start one with `kedge run`, or pull an image from the Images page first."),
                )
            })
    }

    fn container_row(&self, ix: usize, ct: &Container, now: u64, cols: Cols, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = ct.id.clone();
        let selected = self.selected.as_deref() == Some(ct.id.as_str());
        let stats = ct.stats.clone().unwrap_or_default();
        let memory = if ct.running() {
            let pct = match (stats.mem, stats.mem_limit) {
                (Some(m), Some(l)) if l > 0 => Some((m as f32 / l as f32).min(1.0)),
                _ => None,
            };
            div()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(bytes(stats.mem))
                        .when_some(stats.mem_limit, |d, l| d.child(div().text_color(c(MIST)).child(format!("of {}", bytes(Some(l)))))),
                )
                .when_some(pct, |d, p| {
                    d.child(
                        div()
                            .mt_1()
                            .w(px(96.))
                            .h(px(4.))
                            .rounded(px(2.))
                            .bg(c(RIB))
                            .child(div().h_full().w(relative(p)).rounded(px(2.)).bg(c(if p > 0.85 { HALT } else { FOG }))),
                    )
                })
                .into_any_element()
        } else {
            div().text_color(c(MIST)).child("–").into_any_element()
        };
        let network = if !ct.running() {
            div().text_color(c(MIST)).child("–")
        } else if ct.net != "host" && ct.net != "none" {
            div()
                .child(ct.ip.clone().unwrap_or_else(|| "–".into()))
                .when(ct.net != "bridge", |d| d.child(div().text_xs().text_color(c(MIST)).child(format!("on {}", ct.net))))
                .when(!ct.ports.is_empty(), |d| {
                    d.child(div().text_xs().text_color(c(MIST)).child(ct.ports.iter().map(|p| p.replacen(':', " → ", 1)).collect::<Vec<_>>().join(", ")))
                })
        } else if ct.net == "host" {
            div().child("Host network")
        } else {
            div().child("No network")
        };
        let busy = self.busy.get(&ct.id).copied();
        let actions = {
            let mut row = div().w(px(150.)).flex_shrink_0().flex().justify_end().gap_1();
            if ct.live() {
                let id = id.clone();
                row = row.child(
                    Button::new(SharedString::from(format!("stop-{ix}")))
                        .label("Stop")
                        .small()
                        .loading(busy == Some("stop"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.act(id.clone(), "stop", cx);
                        })),
                );
            } else {
                if ct.can_start {
                    let id = id.clone();
                    row = row.child(
                        Button::new(SharedString::from(format!("start-{ix}")))
                            .label("Start")
                            .small()
                            .loading(busy == Some("start"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.act(id.clone(), "start", cx);
                            })),
                    );
                }
                let id2 = id.clone();
                let arming = self.arming(&format!("rm:{}", ct.id));
                row = row.child(
                    Button::new(SharedString::from(format!("rm-{ix}")))
                        .label(if arming { "Confirm" } else { "Remove" })
                        .small()
                        .when(arming, |b| b.danger())
                        .loading(busy == Some("remove"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.act(id2.clone(), "remove", cx);
                        })),
                );
            }
            row
        };
        let dot = status_dot(ct);
        div()
            .id(SharedString::from(format!("row-{}", ct.id)))
            .flex()
            .items_center()
            .px(px(10.))
            .py(px(10.))
            .border_b_1()
            .border_color(c(RIB))
            .cursor_pointer()
            .when(selected, |d| d.bg(c(HULL)))
            .hover(|s| s.bg(c(HULL)))
            .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx)))
            .child(
                div()
                    .w(px(210.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(dot)
                    .child(
                        div()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(ct.name.clone()))
                            .child(div().text_xs().text_color(c(MIST)).font_family(cx.theme().mono_font_family.clone()).child(ct.short_id().to_string())),
                    ),
            )
            .when(cols.image, |d| {
                d.child(
                    div()
                        .w(px(170.))
                        .flex_shrink_0()
                        .min_w_0()
                        .child(div().truncate().child(ct.image.clone()))
                        .when_some(ct.stack.clone(), |d, s| d.child(div().text_xs().text_color(c(MIST)).child(format!("Stack {s}")))),
                )
            })
            .when(!cols.command, |d| d.child(div().flex_1()))
            .when(cols.command, |d| d.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr_6()
                    .child(
                        div()
                            .text_sm()
                            .text_color(c(MIST))
                            .font_family(cx.theme().mono_font_family.clone())
                            .truncate()
                            .child(ct.command.join(" ")),
                    ),
            ))
            .child(
                div()
                    .w(px(200.))
                    .flex_shrink_0()
                    .pr_2()
                    .child(status_short(ct, now))
                    .when_some(health_label(ct), |d, h| {
                        d.child(div().text_xs().text_color(c(match h {
                            "Healthy" => GO,
                            "Unhealthy" => HALT,
                            _ => MIST,
                        })).child(h))
                    }),
            )
            .child(div().w(px(150.)).flex_shrink_0().child(memory))
            .when(cols.cpu, |d| {
                d.child(div().w(px(64.)).flex_shrink_0().child(match self.cpu_pct.get(&ct.id) {
                    Some(p) if ct.running() => format!("{p:.1}%"),
                    _ => "–".into(),
                }))
            })
            .when(cols.network, |d| d.child(div().w(px(140.)).flex_shrink_0().child(network)))
            .child(actions)
    }

    fn panel(&self, ct: &Container, now: u64, full_width: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        let id = ct.id.clone();
        let busy = self.busy.get(&ct.id).copied();
        let mut buttons = div().flex().gap_1();
        let button = |key: &'static str, label: &'static str, action: &'static str, id: String, cx: &mut Context<Self>| {
            Button::new(key).label(label).small().loading(busy == Some(action)).on_click(cx.listener(move |this, _, _, cx| {
                this.act(id.clone(), action, cx);
            }))
        };
        if ct.live() {
            if ct.running() {
                buttons = buttons.child(button("p-restart", "Restart", "restart", id.clone(), cx));
            }
            buttons = buttons.child(button("p-stop", "Stop", "stop", id.clone(), cx));
        } else if ct.can_start {
            buttons = buttons.child(button("p-start", "Start", "start", id.clone(), cx));
        }
        let arming = self.arming(&format!("rm:{}", ct.id));
        let id_rm = id.clone();
        buttons = buttons.child(
            Button::new("p-remove")
                .label(if arming { "Confirm remove" } else { "Remove" })
                .small()
                .when(arming, |b| b.danger())
                .on_click(cx.listener(move |this, _, _, cx| this.act(id_rm.clone(), "remove", cx))),
        );

        let tab_ix = match self.tab {
            PanelTab::Logs => 0,
            PanelTab::Exec => 1,
            PanelTab::Details => 2,
        };
        let well = || {
            div()
                .flex_1()
                .min_h_0()
                .bg(c(INK))
                .border_1()
                .border_color(c(RIB))
                .rounded(px(4.))
                .p_3()
                .font_family(mono.clone())
                .text_xs()
        };
        let body = match self.tab {
            PanelTab::Logs => {
                let content = if !self.logs_available {
                    div().text_color(c(MIST)).child("This container was started in a terminal, so its output went there instead of to a log.")
                } else if self.logs.is_empty() {
                    div().text_color(c(MIST)).child("No output yet.")
                } else {
                    div().child(self.logs.clone())
                };
                well().id("logs").overflow_y_scroll().track_scroll(&self.log_scroll).child(content).into_any_element()
            }
            PanelTab::Exec => {
                let lines = self.exec_lines.iter().map(|(text, kind)| {
                    div().text_color(c(match kind {
                        LineKind::Command | LineKind::Note => MIST,
                        LineKind::Out => FOG,
                        LineKind::Err => 0xF0A090,
                    }))
                    .when(matches!(kind, LineKind::Note), |d| d.mb_2())
                    .child(text.clone())
                });
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(Input::new(&self.exec_input).flex_1().disabled(!ct.running()))
                            .child(
                                Button::new("exec-run")
                                    .label("Run")
                                    .primary()
                                    .loading(self.exec_busy)
                                    .disabled(!ct.running())
                                    .on_click(cx.listener(|this, _, window, cx| this.run_exec(window, cx))),
                            ),
                    )
                    .child(
                        well()
                            .id("exec-out")
                            .overflow_y_scroll()
                            .track_scroll(&self.exec_scroll)
                            .when(self.exec_lines.is_empty(), |d| {
                                d.child(div().text_color(c(MIST)).child(if ct.running() {
                                    "Runs inside the container, like `kedge exec`. Each command runs on its own; output appears when it finishes."
                                } else {
                                    "Start the container to run commands in it."
                                }))
                            })
                            .children(lines),
                    )
                    .into_any_element()
            }
            PanelTab::Details => {
                let stats = ct.stats.clone().unwrap_or_default();
                let restart = match ct.restart.as_str() {
                    "" | "no" => "Never".to_string(),
                    "always" => "Always".into(),
                    "unless-stopped" => "Unless you stop it".into(),
                    r if r.starts_with("on-failure:") => format!("If it fails, up to {} times", &r[11..]),
                    _ => "If it fails".into(),
                };
                let mut facts: Vec<(&str, String)> = vec![
                    ("ID", ct.id.clone()),
                    ("Image", ct.image.clone()),
                    ("Command", ct.command.join(" ")),
                    ("Created", format!("{} ago", ago(now.saturating_sub(ct.created)))),
                    (
                        "Network",
                        match ct.net.as_str() {
                            "host" => "Shares this machine's network".into(),
                            "none" => "None".into(),
                            "bridge" => format!("Own IP {}", ct.ip.clone().unwrap_or_default()),
                            net => format!(
                                "Own IP {} on network {net}, where other containers reach it by name",
                                ct.ip.clone().unwrap_or_default()
                            ),
                        },
                    ),
                    (
                        "Ports",
                        if ct.ports.is_empty() {
                            "None published".into()
                        } else {
                            ct.ports.iter().map(|p| p.replacen(':', " → ", 1)).collect::<Vec<_>>().join(", ")
                        },
                    ),
                    (
                        "Restart",
                        if ct.restart_count > 0 {
                            format!("{restart}, restarted {} time{}", ct.restart_count, if ct.restart_count == 1 { "" } else { "s" })
                        } else {
                            restart
                        },
                    ),
                ];
                if let Some(h) = ct.health.as_ref().filter(|_| ct.running()) {
                    let state = match h.status.as_str() {
                        "healthy" => "Healthy".to_string(),
                        "unhealthy" => format!("Unhealthy after {} failed checks in a row", h.failing_streak),
                        _ => "Starting".to_string(),
                    };
                    let last = match &h.last {
                        Some(p) => {
                            let verdict = if p.exit_code == 0 { "passed" } else { "failed" };
                            let out = p.output.trim();
                            let tail = if p.exit_code != 0 && !out.is_empty() {
                                format!(": {}", out.chars().take(200).collect::<String>())
                            } else {
                                String::new()
                            };
                            format!(", last check {} ago {verdict}{tail}", ago(now.saturating_sub(p.start)))
                        }
                        None => ", no check has run yet".into(),
                    };
                    facts.push(("Health", format!("{state}{last}")));
                }
                if ct.running() {
                    facts.push(("Process ID", format!("{} on this machine, 1 inside", ct.pid.unwrap_or(0))));
                    facts.push((
                        "Memory",
                        match stats.mem_limit {
                            Some(l) => format!("{} of {} allowed", bytes(stats.mem), bytes(Some(l))),
                            None => format!("{}, no limit", bytes(stats.mem)),
                        },
                    ));
                    facts.push((
                        "Processes",
                        match stats.pids_limit {
                            Some(l) => format!("{} of {l} allowed", stats.pids.unwrap_or(0)),
                            None => stats.pids.map_or("–".into(), |p| p.to_string()),
                        },
                    ));
                    facts.push(("Watched by", format!("kedge-shim, {}", bytes(ct.shim_pss))));
                }
                div()
                    .id("details")
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(facts.into_iter().map(|(k, v)| {
                        div()
                            .flex()
                            .gap_4()
                            .child(div().w(px(110.)).flex_shrink_0().text_color(c(MIST)).child(k))
                            .child(div().flex_1().min_w_0().child(v))
                    }))
                    .into_any_element()
            }
        };

        div()
            .map(|d| if full_width { d.flex_1().min_w_0() } else { d.w(px(PANEL_W)).flex_shrink_0() })
            .h_full()
            .flex()
            .flex_col()
            .bg(c(HULL))
            .border_l_1()
            .border_color(c(RIB))
            .child(
                div()
                    .px_5()
                    .pt_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(status_dot(ct))
                            .child(div().flex_1().min_w_0().text_2xl().font_weight(FontWeight::SEMIBOLD).truncate().child(ct.name.clone()))
                            .child(buttons)
                            .child(
                                Button::new("p-close")
                                    .label("Close")
                                    .small()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.selected = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(c(MIST))
                            .mt_1()
                            .mb_3()
                            .child(format!("{}, {}", ct.image, status_text(ct, now).to_lowercase())),
                    ),
            )
            .child(
                TabBar::new("panel-tabs")
                    .underline()
                    .px_5()
                    .selected_index(tab_ix)
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.tab = match ix {
                            0 => PanelTab::Logs,
                            1 => PanelTab::Exec,
                            _ => PanelTab::Details,
                        };
                        cx.notify();
                    }))
                    .child(Tab::new().label("Logs"))
                    .child(Tab::new().label("Run a command"))
                    .child(Tab::new().label("Details")),
            )
            .child(div().flex_1().min_h_0().flex().flex_col().p_5().child(body))
    }

    fn images_view(&self, snap: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        let rows = snap.images.iter().enumerate().map(|(ix, img)| {
            let name = img.name.clone();
            let arming = self.arming(&format!("rmi:{}", img.name));
            div()
                .flex()
                .items_center()
                .px(px(10.))
                .py(px(10.))
                .border_b_1()
                .border_color(c(RIB))
                .child(div().w(px(320.)).flex_shrink_0().font_weight(FontWeight::SEMIBOLD).truncate().child(img.name.clone()))
                .child(div().w(px(140.)).flex_shrink_0().font_family(mono.clone()).text_sm().child(img.id.clone()))
                .child(div().w(px(80.)).flex_shrink_0().child(img.layers.max(1).to_string()))
                .child(div().flex_1().min_w_0().pr_2().font_family(mono.clone()).text_sm().text_color(c(MIST)).truncate().child(img.cmd.join(" ")))
                .child(div().w(px(150.)).flex_shrink_0().child(format!("{} ago", ago(snap.now.saturating_sub(img.created)))))
                .child(
                    div().w(px(170.)).flex_shrink_0().flex().justify_end().gap_1().child({
                        let n = img.name.clone();
                        Button::new(SharedString::from(format!("runimg-{ix}")))
                            .label("Run")
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| this.open_run(Some(n.clone()), window, cx)))
                    }).child(
                        Button::new(SharedString::from(format!("rmi-{ix}")))
                            .label(if arming { "Confirm" } else { "Remove" })
                            .small()
                            .when(arming, |b| b.danger())
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_image(name.clone(), cx))),
                    ),
                )
        }).collect::<Vec<_>>();
        div()
            .pt(px(28.))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .max_w(px(560.))
                    .child(Input::new(&self.pull_input).flex_1())
                    .child(
                        Button::new("pull")
                            .label("Pull image")
                            .primary()
                            .loading(self.pulling)
                            .on_click(cx.listener(|this, _, window, cx| this.pull(window, cx))),
                    ),
            )
            .child(
                div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(c(match &self.pull_status {
                                Some((_, true)) => HALT,
                                _ => MIST,
                            }))
                            .child(match &self.pull_status {
                                Some((msg, _)) => msg.clone(),
                                None => "Images come from Docker Hub unless the name starts with a registry, like ghcr.io/org/app.".into(),
                            }),
                    )
                    .when_some(
                        self.pull_status.as_ref().filter(|(m, bad)| *bad && m.contains("kedge login")).map(|(m, _)| {
                            // "run `kedge login ghcr.io` if it's private" → "ghcr.io"
                            m.split("kedge login").nth(1).and_then(|r| r.split('`').next()).unwrap_or("").trim().to_string()
                        }),
                        |d, registry| {
                            d.child(Button::new("pull-signin").label("Sign in").small().on_click(cx.listener(move |this, _, window, cx| {
                                this.open_login(&registry, window, cx)
                            })))
                        },
                    ),
            )
            .child(div().mt_6().mb_2().text_xl().font_weight(FontWeight::SEMIBOLD).child("Images on this machine"))
            .child(
                div()
                    .flex()
                    .px(px(10.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(c(RIB))
                    .text_xs()
                    .text_color(c(MIST))
                    .child(div().w(px(320.)).flex_shrink_0().child("Image"))
                    .child(div().w(px(140.)).flex_shrink_0().child("ID"))
                    .child(div().w(px(80.)).flex_shrink_0().child("Layers"))
                    .child(div().flex_1().child("Default command"))
                    .child(div().w(px(150.)).flex_shrink_0().child("Pulled"))
                    .child(div().w(px(170.)).flex_shrink_0()),
            )
            .children(rows)
            .when(snap.images.is_empty(), |d| d.child(div().py_8().text_color(c(MIST)).child("No images yet. Pull one above to get started.")))
            .child(self.registry_section(snap, cx))
    }

    fn gate(&self, error: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div().flex_1().flex().items_center().justify_center().child(
            div()
                .w(px(600.))
                .flex()
                .flex_col()
                .gap_3()
                .child(div().text_3xl().font_weight(FontWeight::SEMIBOLD).child("Can't reach kedge"))
                .child(div().text_color(c(MIST)).child(error.to_string()))
                .child(div().text_sm().text_color(c(MIST)).child("Kedge keeps trying every few seconds."))
                .child(
                    div().child(
                        Button::new("retry").label("Try again now").primary().on_click(cx.listener(|this, _, _, cx| {
                            this.client = None;
                            this.conn_error = None;
                            this._tasks.clear();
                            this.start_polling(cx);
                            cx.notify();
                        })),
                    ),
                ),
        )
    }
}

fn container_icon(w: Pixels, h: Pixels) -> impl IntoElement {
    div()
        .w(w)
        .h(h)
        .rounded(px(2.))
        .bg(c(HAZARD))
        .flex()
        .items_center()
        .justify_around()
        .px(px(3.))
        .children((0..5).map(move |_| div().w(px(1.5)).h(h * 0.7).bg(c(DECK))))
}

fn status_dot(ct: &Container) -> impl IntoElement {
    let color = if ct.unhealthy() {
        HALT
    } else if ct.running() {
        GO
    } else if ct.status == "restarting" {
        HAZARD
    } else if ct.failed() {
        HALT
    } else {
        MIST
    };
    div().size(px(9.)).flex_shrink_0().rounded_full().bg(c(color))
}

impl Render for KedgeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match (&self.snap, &self.conn_error) {
            (None, Some(err)) => self.gate(err, cx).into_any_element(),
            (None, None) => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(c(MIST))
                .child("Connecting to kedge…")
                .into_any_element(),
            (Some(snap), _) => {
                let snap = snap.clone();
                let panel_open = self.page == Page::Containers
                    && self.selected.as_ref().is_some_and(|id| snap.containers.iter().any(|c| &c.id == id));
                let full_w = f32::from(window.viewport_size().width) - 56.0;
                // Too narrow for both: the panel takes the whole page until it's closed.
                let panel_only = panel_open && full_w - PANEL_W < LIST_MIN_W;
                let list_w = if panel_open { full_w - PANEL_W } else { full_w };
                let page = match self.page {
                    Page::Containers => self.containers_view(&snap, Cols::for_width(list_w), cx).into_any_element(),
                    Page::Stacks => self.stacks_view(cx).into_any_element(),
                    Page::Images => self.images_view(&snap, cx).into_any_element(),
                };
                let panel = match (&self.selected, self.page) {
                    (Some(id), Page::Containers) => snap
                        .containers
                        .iter()
                        .find(|ct| &ct.id == id)
                        .map(|ct| self.panel(ct, snap.now, panel_only, cx).into_any_element()),
                    _ => None,
                };
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(!panel_only, |d| {
                        d.child(div().id("main").flex_1().min_w_0().overflow_y_scroll().px(px(28.)).pb(px(40.)).child(page))
                    })
                    .children(panel)
                    .into_any_element()
            }
        };
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(c(DECK))
            .text_color(c(FOG))
            .child(self.header(cx))
            .child(body)
            .when(self.run.open, |d| d.child(self.run_dialog(window, cx)))
            .child(
                div().absolute().left(px(20.)).bottom(px(20.)).flex().flex_col().gap_2().children(self.toasts.iter().map(|t| {
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(4.))
                        .max_w(px(460.))
                        .text_sm()
                        .bg(c(if t.bad { HALT } else { FOG }))
                        .text_color(c(if t.bad { 0xFFFFFF } else { DECK }))
                        .child(t.text.clone())
                })),
            )
    }
}
