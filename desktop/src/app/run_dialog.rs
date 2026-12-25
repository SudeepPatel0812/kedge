//! "Run a container": a form over the window, like the web dashboard's.

use super::*;

pub(super) struct RunForm {
    pub open: bool,
    pub image: Entity<InputState>,
    pub name: Entity<InputState>,
    pub cmd: Entity<InputState>,
    pub ports: Entity<InputState>,
    pub env: Entity<InputState>,
    pub volumes: Entity<InputState>,
    pub memory: Entity<InputState>,
    pub restart: &'static str,
    pub error: Option<String>,
    pub busy: bool,
    /// Latest output line (pull progress) while it's starting.
    pub progress: Option<String>,
}

pub(super) fn input(window: &mut Window, cx: &mut Context<KedgeApp>, placeholder: &'static str) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
}

fn multi(window: &mut Window, cx: &mut Context<KedgeApp>, placeholder: &'static str) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).multi_line(true).rows(3).placeholder(placeholder))
}

const RESTARTS: [(&str, &str); 4] =
    [("", "Never"), ("unless-stopped", "Unless stopped"), ("always", "Always"), ("on-failure", "If it fails")];

impl RunForm {
    pub fn new(window: &mut Window, cx: &mut Context<KedgeApp>) -> Self {
        Self {
            open: false,
            image: input(window, cx, "e.g. nginx:alpine"),
            name: input(window, cx, "Optional; kedge picks one"),
            cmd: input(window, cx, "Leave empty to use the image's default"),
            ports: input(window, cx, "e.g. 8080:80"),
            env: multi(window, cx, "NAME=value, one per line"),
            volumes: multi(window, cx, "/path/on/this/machine:/path/in/container, one per line"),
            memory: input(window, cx, "e.g. 256m"),
            restart: "",
            error: None,
            busy: false,
            progress: None,
        }
    }
}

fn field(label: &'static str, hint: Option<&'static str>, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().font_weight(FontWeight::MEDIUM).child(label))
        .child(control)
        .when_some(hint, |d, h| d.child(div().text_xs().text_color(c(MIST)).child(h)))
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

impl KedgeApp {
    pub(super) fn open_run(&mut self, image: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let f = &self.run;
        for (input, value) in [
            (&f.image, image.clone().unwrap_or_default()),
            (&f.name, String::new()),
            (&f.cmd, String::new()),
            (&f.ports, String::new()),
            (&f.env, String::new()),
            (&f.volumes, String::new()),
            (&f.memory, String::new()),
        ] {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        self.run.restart = "";
        self.run.error = None;
        self.run.open = true;
        let focus = if image.is_some() { &self.run.name } else { &self.run.image };
        let handle = focus.read(cx).focus_handle(cx);
        window.focus(&handle);
        cx.notify();
    }

    pub(super) fn submit_run(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        if self.run.busy {
            return;
        }
        let read = |e: &Entity<InputState>, cx: &Context<Self>| e.read(cx).value().to_string();
        let image = read(&self.run.image, cx).trim().to_string();
        if image.is_empty() {
            self.run.error = Some("Enter the image to run, like nginx:alpine.".into());
            cx.notify();
            return;
        }
        let cmd = match shell_split(read(&self.run.cmd, cx).trim()) {
            Ok(c) => c,
            Err(e) => {
                self.run.error = Some(format!("Command: {e}"));
                cx.notify();
                return;
            }
        };
        let ports: Vec<String> = read(&self.run.ports, cx)
            .split([',', ' ', '\n'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        let env = lines(&read(&self.run.env, cx));
        if let Some(bad) = env.iter().find(|e| !e.contains('=')) {
            self.run.error = Some(format!("Environment: {bad:?} should be NAME=value."));
            cx.notify();
            return;
        }
        let name = read(&self.run.name, cx).trim().to_string();
        let memory = read(&self.run.memory, cx).trim().to_string();
        let mut body = json!({
            "image": image,
            "cmd": cmd,
            "ports": ports,
            "env": env,
            "volumes": lines(&read(&self.run.volumes, cx)),
        });
        if !name.is_empty() {
            body["name"] = json!(name);
        }
        if !memory.is_empty() {
            body["memory"] = json!(memory);
        }
        if !self.run.restart.is_empty() {
            body["restart"] = json!(self.run.restart);
        }
        self.run.busy = true;
        self.run.error = None;
        cx.notify();
        let (job, progress) = self.track_job(&client, |a, line| a.run.progress = Some(line), cx);
        body["job"] = json!(job);
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { client.post("containers", body) }).await;
            drop(progress);
            let _ = this.update(cx, |a, cx| {
                a.run.busy = false;
                a.run.progress = None;
                match res {
                    Ok(r) => {
                        a.run.open = false;
                        a.toast(format!("Started {}", r["name"].as_str().unwrap_or(&image)), false, cx);
                        a.page = Page::Containers;
                        if let Some(id) = r["id"].as_str() {
                            a.select(id, cx);
                        }
                        a.refresh(cx);
                    }
                    Err(e) => a.run.error = Some(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_dialog(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let f = &self.run;
        let restart = div().flex().gap_1().children(RESTARTS.iter().map(|(value, label)| {
            let value: &'static str = value;
            Button::new(SharedString::from(format!("restart-{label}")))
                .label(*label)
                .small()
                .when(f.restart == value, |b| b.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run.restart = value;
                    cx.notify();
                }))
        }));
        let max_h = f32::from(window.viewport_size().height) - 48.0;
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(black().opacity(0.55))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("run-dialog")
                    .w(px(640.))
                    .max_h(px(max_h))
                    .overflow_y_scroll()
                    .bg(c(HULL))
                    .border_1()
                    .border_color(c(RIB))
                    .rounded(px(6.))
                    .p(px(24.))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("Run a container"))
                            .child(div().text_color(c(MIST)).child(
                                "It starts in the background. If the image isn't on this machine yet, kedge pulls it first.",
                            )),
                    )
                    .when_some(f.error.clone(), |d, e| {
                        d.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(px(4.))
                                .border_1()
                                .border_color(c(HALT))
                                .bg(c(HALT).opacity(0.12))
                                .text_color(c(0xF4B3A6))
                                .text_sm()
                                .child(e),
                        )
                    })
                    .child(field("Image", None, Input::new(&f.image)))
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(field("Name", None, Input::new(&f.name)).flex_1())
                            .child(field("Memory limit", None, Input::new(&f.memory)).w(px(180.))),
                    )
                    .child(field("Command", None, Input::new(&f.cmd)))
                    .child(field("Ports", Some("THIS MACHINE:CONTAINER. Separate several with commas."), Input::new(&f.ports)))
                    .child(field("Environment", None, Input::new(&f.env)))
                    .child(field("Folders", Some("Or a volume name instead of a path: data:/var/lib/data"), Input::new(&f.volumes)))
                    .child(field("Restart", Some("Restarted containers also come back after this machine reboots."), restart))
                    .when_some(f.progress.clone(), |d, line| d.child(div().text_sm().text_color(c(MIST)).truncate().child(line)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(Button::new("run-cancel").label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                                this.run.open = false;
                                cx.notify();
                            })))
                            .child(
                                Button::new("run-submit")
                                    .label("Run container")
                                    .primary()
                                    .loading(f.busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.submit_run(cx))),
                            ),
                    ),
            )
    }
}
