//! The Stacks page: compose projects. A list with each service's state and
//! Deploy / Stop / Delete, and an editor for the compose file.

use super::run_dialog::input;
use super::*;

const TEMPLATE: &str = "services:\n  web:\n    image: nginx:alpine\n    ports:\n      - \"8080:80\"\n";

pub(super) struct StacksState {
    pub list: Vec<Stack>,
    pub loaded: bool,
    /// Stack open in the editor; `new` when making one.
    pub open: Option<String>,
    pub new: bool,
    pub name: Entity<InputState>,
    pub yaml: Entity<InputState>,
    /// Deploy output or an error, shown under the editor.
    pub output: Option<(String, bool)>,
    pub busy: Option<(String, &'static str)>,
    /// Latest output line of the deploy that's running.
    pub progress: Option<String>,
}

impl StacksState {
    pub fn new(window: &mut Window, cx: &mut Context<KedgeApp>) -> Self {
        Self {
            list: Vec::new(),
            loaded: false,
            open: None,
            new: false,
            name: input(window, cx, "my-stack"),
            yaml: cx.new(|cx| InputState::new(window, cx).code_editor("yaml").line_number(true)),
            output: None,
            busy: None,
            progress: None,
        }
    }
}

impl KedgeApp {
    pub(super) fn load_stacks(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { client.get::<StackList>("stacks") }).await;
            let _ = this.update(cx, |a, cx| {
                if let Ok(l) = res {
                    a.stacks.list = l.stacks;
                    a.stacks.loaded = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_stack(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let yaml = match &name {
            Some(n) => self.stacks.list.iter().find(|s| &s.name == n).and_then(|s| s.yaml.clone()).unwrap_or_default(),
            None => TEMPLATE.to_string(),
        };
        self.stacks.new = name.is_none();
        self.stacks.open = Some(name.clone().unwrap_or_default());
        self.stacks.output = None;
        self.stacks.name.update(cx, |s, cx| s.set_value("", window, cx));
        self.stacks.yaml.update(cx, |s, cx| s.set_value(yaml, window, cx));
        let target = if name.is_none() { &self.stacks.name } else { &self.stacks.yaml };
        let handle = target.read(cx).focus_handle(cx);
        window.focus(&handle);
        cx.notify();
    }

    fn stack_call(&mut self, name: String, action: &'static str, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        if action == "delete" && !self.confirmed(&format!("stack-rm:{name}"), cx) {
            return;
        }
        let (doing, done) = match action {
            "up" => ("Deploying", "Deployed"),
            "down" => ("Stopping", "Stopped"),
            _ => ("Deleting", "Deleted"),
        };
        self.stacks.busy = Some((name.clone(), action));
        self.toast(format!("{doing} {name}…"), false, cx);
        let (job, progress) = self.track_job(&client, |a, line| a.stacks.progress = Some(line), cx);
        cx.spawn(async move |this, cx| {
            let path = format!("stacks/{name}/{action}");
            let res = cx.background_executor().spawn(async move { client.post(&path, json!({ "job": job })) }).await;
            drop(progress);
            let _ = this.update(cx, |a, cx| {
                a.stacks.busy = None;
                a.stacks.progress = None;
                let show_here = a.stacks.open.as_deref() == Some(name.as_str());
                match res {
                    Ok(r) => {
                        a.toast(format!("{done} {name}"), false, cx);
                        if show_here {
                            a.stacks.output = Some((r["output"].as_str().unwrap_or("").to_string(), false));
                        }
                        if action == "delete" && show_here {
                            a.stacks.open = None;
                        }
                    }
                    Err(e) => {
                        a.toast(format!("{e:#}"), true, cx);
                        if show_here {
                            a.stacks.output = Some((format!("{e:#}"), true));
                        }
                    }
                }
                a.load_stacks(cx);
                a.refresh(cx);
            });
        })
        .detach();
    }

    fn save_stack(&mut self, deploy: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        let name = if self.stacks.new {
            self.stacks.name.read(cx).value().trim().to_string()
        } else {
            self.stacks.open.clone().unwrap_or_default()
        };
        if name.is_empty() {
            self.stacks.output = Some(("Give the stack a name first.".into(), true));
            cx.notify();
            return;
        }
        let yaml = self.stacks.yaml.read(cx).value().to_string();
        self.stacks.busy = Some((name.clone(), if deploy { "up" } else { "save" }));
        self.stacks.output = None;
        cx.notify();
        let (job, progress) = self.track_job(&client, |a, line| a.stacks.progress = Some(line), cx);
        cx.spawn(async move |this, cx| {
            let n = name.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    let saved = client.post("stacks/save", json!({ "name": n, "yaml": yaml }))?;
                    let name = saved["name"].as_str().unwrap_or(&n).to_string();
                    let mut text: Vec<String> = saved["warnings"]
                        .as_array()
                        .map(|w| w.iter().filter_map(|x| x.as_str()).map(|x| format!("warning: {x}")).collect())
                        .unwrap_or_default();
                    if deploy {
                        let up = client.post(&format!("stacks/{name}/up"), json!({ "job": job }))?;
                        text.push(up["output"].as_str().unwrap_or("").to_string());
                    } else {
                        text.push(format!("Saved {name}."));
                    }
                    anyhow::Ok((name, text.join("\n")))
                })
                .await;
            drop(progress);
            let _ = this.update(cx, |a, cx| {
                a.stacks.busy = None;
                a.stacks.progress = None;
                match res {
                    Ok((saved_name, out)) => {
                        a.stacks.new = false;
                        a.stacks.open = Some(saved_name.clone());
                        a.stacks.output = Some((out, false));
                        a.toast(if deploy { format!("Deployed {saved_name}") } else { format!("Saved {saved_name}") }, false, cx);
                    }
                    Err(e) => a.stacks.output = Some((format!("{e:#}"), true)),
                }
                a.load_stacks(cx);
                a.refresh(cx);
            });
        })
        .detach();
    }

    fn download_stack(&mut self, cx: &mut Context<Self>) {
        let yaml = self.stacks.yaml.read(cx).value().to_string();
        let dir = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| ".".into());
        let rx = cx.prompt_for_new_path(&dir, Some("compose.yaml"));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else { return };
            let res = std::fs::write(&path, yaml);
            let _ = this.update(cx, |a, cx| match res {
                Ok(()) => a.toast(format!("Saved {}", path.display()), false, cx),
                Err(e) => a.toast(format!("Couldn't save {}: {e}", path.display()), true, cx),
            });
        })
        .detach();
    }

    fn stack_card(&self, ix: usize, st: &Stack, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let name = st.name.clone();
        let open = self.stacks.open.as_deref() == Some(st.name.as_str()) && !self.stacks.new;
        let busy = self.stacks.busy.as_ref().filter(|(n, _)| *n == st.name).map(|(_, a)| *a);
        let total = st.services.len();
        let summary = if st.running == 0 {
            if st.services.iter().all(|s| s.status == "not started") { "Not deployed".to_string() } else { "Stopped".to_string() }
        } else {
            format!("{} of {total} running", st.running)
        };
        let arming = self.arming(&format!("stack-rm:{}", st.name));
        let services = st.services.iter().map(|s| {
            let color = match s.status.as_str() {
                "running" => GO,
                "exited" => HALT,
                _ => MIST,
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_sm()
                .child(div().size(px(7.)).rounded_full().bg(c(color)))
                .child(div().font_weight(FontWeight::MEDIUM).child(s.name.clone()))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(c(MIST))
                        .child(s.image.clone().unwrap_or_default() + &if s.ports.is_empty() { String::new() } else { format!(", {}", s.ports.join(", ")) }),
                )
        });
        let (n1, n2, n3) = (name.clone(), name.clone(), name.clone());
        div()
            .id(SharedString::from(format!("stack-{ix}")))
            .p_3()
            .rounded(px(4.))
            .border_1()
            .border_color(c(if open { HAZARD } else { RIB }))
            .bg(c(HULL))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.open_stack(Some(n1.clone()), window, cx)))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).flex_1().truncate().child(st.name.clone()))
                    .child(div().text_sm().text_color(c(if st.running > 0 { GO } else { MIST })).child(summary)),
            )
            .when(!st.saved, |d| d.child(div().text_xs().text_color(c(MIST)).child("Started from the command line")))
            .when_some(st.error.clone(), |d, e| d.child(div().text_xs().text_color(c(HALT)).child(e)))
            .child(div().mt_2().flex().flex_col().gap_1().children(services))
            .when_some(self.stacks.progress.clone().filter(|_| busy.is_some()), |d, line| {
                d.child(div().mt_2().text_xs().text_color(c(MIST)).truncate().child(line))
            })
            .child(
                div()
                    .mt_3()
                    .flex()
                    .gap_1()
                    .when(st.saved, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("stack-up-{ix}")))
                                .label(if st.running > 0 { "Redeploy" } else { "Deploy" })
                                .small()
                                .primary()
                                .loading(busy == Some("up"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.stack_call(n2.clone(), "up", cx);
                                })),
                        )
                    })
                    .when(st.running > 0 || st.services.iter().any(|s| s.status == "exited"), |d| {
                        let n = name.clone();
                        d.child(
                            Button::new(SharedString::from(format!("stack-down-{ix}")))
                                .label("Stop")
                                .small()
                                .loading(busy == Some("down"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.stack_call(n.clone(), "down", cx);
                                })),
                        )
                    })
                    .when(st.saved, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("stack-rm-{ix}")))
                                .label(if arming { "Confirm delete" } else { "Delete" })
                                .small()
                                .when(arming, |b| b.danger())
                                .loading(busy == Some("delete"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.stack_call(n3.clone(), "delete", cx);
                                })),
                        )
                    }),
            )
    }

    fn stack_editor(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let s = &self.stacks;
        let open = s.open.clone().unwrap_or_default();
        let saved = s.new || s.list.iter().any(|x| x.name == open && x.saved);
        let busy = s.busy.as_ref().map(|(_, a)| *a);
        let mono = cx.theme().mono_font_family.clone();
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(if s.new {
                        div().w(px(260.)).child(Input::new(&s.name)).into_any_element()
                    } else {
                        div().text_xl().font_weight(FontWeight::SEMIBOLD).flex_1().truncate().child(open.clone()).into_any_element()
                    })
                    .when(s.new, |d| d.child(div().flex_1().text_sm().text_color(c(MIST)).child("Letters, digits and - only")))
                    .child(Button::new("stack-close").label("Close").small().ghost().on_click(cx.listener(|this, _, _, cx| {
                        this.stacks.open = None;
                        this.stacks.new = false;
                        cx.notify();
                    }))),
            )
            .child(if saved {
                div()
                    .h(px(380.))
                    .border_1()
                    .border_color(c(RIB))
                    .rounded(px(4.))
                    .bg(c(INK))
                    .child(Input::new(&s.yaml).h_full().font_family(mono.clone()).text_sm())
                    .into_any_element()
            } else {
                div()
                    .text_color(c(MIST))
                    .child("This project was started with `kedge compose up` from the command line, so its compose file lives where you ran that. You can stop it here.")
                    .into_any_element()
            })
            .when(saved, |d| {
                d.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("stack-deploy")
                                .label("Save and deploy")
                                .primary()
                                .loading(busy == Some("up"))
                                .on_click(cx.listener(|this, _, _, cx| this.save_stack(true, cx))),
                        )
                        .child(Button::new("stack-save").label("Save").loading(busy == Some("save")).on_click(cx.listener(|this, _, _, cx| this.save_stack(false, cx))))
                        .child(div().flex_1())
                        .child(Button::new("stack-download").label("Download compose.yaml").on_click(cx.listener(|this, _, _, cx| this.download_stack(cx)))),
                )
                .child(div().text_xs().text_color(c(MIST)).child(
                    "A standard compose file: the download runs the same way with `kedge compose up` or `docker compose up` anywhere.",
                ))
            })
            .when_some(s.progress.clone(), |d, line| d.child(div().text_sm().text_color(c(MIST)).truncate().child(line)))
            .when_some(s.output.clone(), |d, (text, bad)| {
                d.child(
                    div()
                        .id("stack-output")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .p_3()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(c(if bad { HALT } else { RIB }))
                        .bg(c(INK))
                        .font_family(mono)
                        .text_xs()
                        .text_color(c(if bad { 0xF4B3A6 } else { FOG }))
                        .child(text),
                )
            })
    }

    pub(super) fn stacks_view(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let cards: Vec<_> = self.stacks.list.iter().enumerate().map(|(ix, st)| self.stack_card(ix, st, cx).into_any_element()).collect();
        let empty = self.stacks.loaded && self.stacks.list.is_empty();
        div()
            .pt(px(28.))
            .child(div().text_3xl().font_weight(FontWeight::SEMIBOLD).mb_1().child("Stacks"))
            .child(div().text_color(c(MIST)).mb_5().max_w(px(760.)).child(
                "A stack is a group of containers that run together, described in one compose file. Edit it here, deploy it with one click, and download the file to run the same setup on any server.",
            ))
            .child(
                div()
                    .flex()
                    .gap_6()
                    .items_start()
                    .child(
                        div()
                            .w(px(380.))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(div().flex().child(
                                Button::new("stack-new").label("New stack").primary().on_click(cx.listener(|this, _, window, cx| this.open_stack(None, window, cx))),
                            ))
                            .when(empty, |d| d.child(div().text_color(c(MIST)).child("No stacks yet. Make one, or run `kedge compose up` in a folder with a compose file.")))
                            .children(cards),
                    )
                    .child(if self.stacks.open.is_some() {
                        self.stack_editor(cx).into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_w_0()
                            .p_6()
                            .border_1()
                            .border_color(c(RIB))
                            .rounded(px(4.))
                            .text_color(c(MIST))
                            .child("Pick a stack to edit its compose file, or make a new one. Services in a stack reach each other by service name, on a network of their own.")
                            .into_any_element()
                    }),
            )
    }
}
