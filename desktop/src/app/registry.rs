//! Registry sign-ins on the Images page (`kedge login`).

use super::run_dialog::input;
use super::*;

pub(super) struct LoginForm {
    pub open: bool,
    pub registry: Entity<InputState>,
    pub user: Entity<InputState>,
    pub pass: Entity<InputState>,
    pub error: Option<String>,
    pub busy: bool,
}

impl LoginForm {
    pub fn new(window: &mut Window, cx: &mut Context<KedgeApp>) -> Self {
        Self {
            open: false,
            registry: input(window, cx, "Docker Hub, or a host like ghcr.io"),
            user: input(window, cx, "Username"),
            pass: cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Password or access token")),
            error: None,
            busy: false,
        }
    }
}

impl KedgeApp {
    pub(super) fn open_login(&mut self, registry: &str, window: &mut Window, cx: &mut Context<Self>) {
        let f = &self.login;
        f.registry.update(cx, |s, cx| s.set_value(registry.to_string(), window, cx));
        f.user.update(cx, |s, cx| s.set_value("", window, cx));
        f.pass.update(cx, |s, cx| s.set_value("", window, cx));
        self.login.error = None;
        self.login.open = true;
        let target = if registry.is_empty() { &self.login.registry } else { &self.login.user };
        let handle = target.read(cx).focus_handle(cx);
        window.focus(&handle);
        cx.notify();
    }

    fn submit_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        let registry = self.login.registry.read(cx).value().trim().to_string();
        let username = self.login.user.read(cx).value().trim().to_string();
        let password = self.login.pass.read(cx).value().to_string();
        if username.is_empty() || password.is_empty() {
            self.login.error = Some("Enter a username and a password or access token.".into());
            cx.notify();
            return;
        }
        // Don't keep the password around in the form.
        self.login.pass.update(cx, |s, cx| s.set_value("", window, cx));
        self.login.busy = true;
        self.login.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let body = json!({ "registry": registry, "username": username, "password": password });
            let res = cx.background_executor().spawn(async move { client.post("registry/login", body) }).await;
            let _ = this.update(cx, |a, cx| {
                a.login.busy = false;
                match res {
                    Ok(r) => {
                        a.login.open = false;
                        let msg = r["output"].as_str().unwrap_or("Signed in").replacen("Logged in to", "Signed in to", 1);
                        a.toast(msg, false, cx);
                        a.pull_status = None;
                    }
                    Err(e) => a.login.error = Some(format!("{e:#}").replacen("login to", "Sign-in to", 1)),
                }
                a.refresh(cx);
            });
        })
        .detach();
    }

    fn logout(&mut self, registry: String, name: String, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { client.post("registry/logout", json!({ "registry": registry })) }).await;
            let _ = this.update(cx, |a, cx| {
                match res {
                    Ok(_) => a.toast(format!("Signed out of {name}"), false, cx),
                    Err(e) => a.toast(format!("{e:#}"), true, cx),
                }
                a.refresh(cx);
            });
        })
        .detach();
    }

    pub(super) fn registry_section(&self, snap: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let f = &self.login;
        let rows = snap.logins.iter().enumerate().map(|(ix, l)| {
            let (reg, name) = (l.registry.clone(), l.name.clone());
            div()
                .flex()
                .items_center()
                .px(px(10.))
                .py(px(10.))
                .border_b_1()
                .border_color(c(RIB))
                .child(div().w(px(320.)).flex_shrink_0().font_weight(FontWeight::SEMIBOLD).child(l.name.clone()))
                .child(div().flex_1().child(l.username.clone()))
                .child(
                    Button::new(SharedString::from(format!("logout-{ix}")))
                        .label("Sign out")
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| this.logout(reg.clone(), name.clone(), cx))),
                )
        });
        let form = div()
            .mt_3()
            .p_4()
            .w(px(640.))
            .rounded(px(4.))
            .border_1()
            .border_color(c(RIB))
            .bg(c(HULL))
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_sm().text_color(c(MIST)).child(
                "Saved on this machine so kedge can pull private images. Where the registry offers access tokens, use one instead of your account password.",
            ))
            .when_some(f.error.clone(), |d, e| d.child(div().text_sm().text_color(c(HALT)).child(e)))
            .child(Input::new(&f.registry))
            .child(div().flex().gap_2().child(Input::new(&f.user).flex_1()).child(Input::new(&f.pass).flex_1()))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("login-cancel").label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.login.open = false;
                        cx.notify();
                    })))
                    .child(
                        Button::new("login-submit")
                            .label("Sign in")
                            .primary()
                            .loading(f.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.submit_login(window, cx))),
                    ),
            );
        div()
            .child(
                div()
                    .mt_8()
                    .mb_2()
                    .flex()
                    .items_center()
                    .child(div().flex_1().text_xl().font_weight(FontWeight::SEMIBOLD).child("Registry sign-ins"))
                    .when(!f.open, |d| {
                        d.child(Button::new("login-open").label("Sign in to a registry").small().on_click(cx.listener(|this, _, window, cx| {
                            this.open_login("", window, cx)
                        })))
                    }),
            )
            .when(snap.logins.is_empty() && !f.open, |d| {
                d.child(div().text_color(c(MIST)).max_w(px(720.)).child(
                    "You aren't signed in to any registry. Public images don't need it. Private images do, and on Docker Hub signing in also raises how many images you can pull per hour.",
                ))
            })
            .children(rows)
            .when(f.open, |d| d.child(form))
    }
}
