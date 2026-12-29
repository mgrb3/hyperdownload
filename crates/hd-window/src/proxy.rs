//! The proxy row of Settings: Windows' own proxy, one the user gives, or none; and a test of the connection.

use gpui::*;
use rf_ui::{FluentBuilder as _, Icon, IconName as I, h_flex, v_flex};
use rf_ui::tokens::{icon, space, typography as ty};
use serde_json::{Value, json};

use crate::ask::{Field, Question};
use crate::downloads::Downloads;
use crate::view::button;

#[derive(Default)]
pub struct Proxy {
    /// What the engine has. The password is never in it, only whether there is one.
    now: Value,
    busy: bool,
    /// The last test: whether it went through, and what it said.
    tested: Option<(bool, String)>,
}

/// What the test said, in one line.
fn result(v: &Value) -> (bool, String) {
    if v["ok"] == true {
        let through = v["effectiveProxy"].as_str().filter(|s| !matches!(*s, "" | "direct")).map_or_else(|| "without a proxy".to_owned(), |s| format!("through {s}"));
        (true, format!("It works, {through} ({} ms).", v["elapsedMs"].as_u64().unwrap_or_default()))
    } else {
        (false, v["error"].as_str().unwrap_or("The connection did not work.").to_owned())
    }
}

impl Downloads {
    /// Asks the engine again, after `first` when something is changed.
    pub fn load_proxy(&mut self, first: Option<Value>, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        self.proxy.busy = true;
        if first.is_some() { self.proxy.tested = None; }
        cx.spawn(async move |this, cx| {
            let (changed, now) = cx.background_spawn(async move {
                let changed = first.map_or(Ok(Value::Null), |cfg| client.rpc("hd.setProxy", vec![cfg]));
                (changed, client.rpc("hd.getProxy", vec![]))
            }).await;
            let _ = this.update(cx, |v, cx| {
                v.proxy.busy = false;
                if let Err(e) = changed { v.error = Some(e); }
                if let Ok(now) = now { v.proxy.now = now; }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn set_proxy_mode(&mut self, mode: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let mut cfg = self.proxy.now.clone();
        if !cfg.is_object() { return; }
        if mode != "manual" {
            cfg["mode"] = json!(mode);
            cfg["keepPassword"] = json!(true);
            return self.load_proxy(Some(cfg), cx);
        }
        let text = |key: &str| cfg[key].as_str().unwrap_or_default().to_owned();
        let has = cfg["hasPassword"] == true;
        let fields = vec![
            Field::new("Address, such as http://127.0.0.1:8080 or socks5://host:1080", text("url")),
            Field::new("User name (optional)", text("username")),
            Field { label: if has { "Password (empty keeps the saved one)" } else { "Password (optional)" }, text: String::new(), secret: true },
            Field::new("Sites without the proxy, separated by commas", text("bypass")),
        ];
        let question = Question { title: "Proxy", ok: "Save", hint: "HTTP, HTTPS and SOCKS proxies work.", fields, extra: None };
        self.ask(question, window, cx, move |v, texts, cx| {
            let [url, name, password, bypass] = texts.try_into().unwrap_or_default();
            if url.is_empty() { return Err("Enter the proxy’s address."); }
            v.load_proxy(Some(json!({ "mode": "manual", "url": url, "username": name, "password": password,
                "keepPassword": password.is_empty() && !name.is_empty(), "bypass": bypass })), cx);
            Ok(())
        });
    }

    fn test_proxy(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        if self.proxy.busy { return; }
        self.proxy.busy = true;
        self.proxy.tested = None;
        cx.spawn(async move |this, cx| {
            // (a proxy that does not answer takes its time)
            let tried = cx.background_spawn(async move { client.rpc_for("hd.testProxy", vec![json!({})], 60) }).await;
            let _ = this.update(cx, |v, cx| {
                v.proxy.busy = false;
                v.proxy.tested = Some(tried.map_or_else(|e| (false, e), |r| result(&r)));
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    pub fn proxy_choices(&self, focus: &FocusHandle, cx: &Context<Self>) -> Div {
        let p = self.look.palette;
        let now = self.proxy.now["mode"].as_str().unwrap_or_default();
        let mut row = h_flex().flex_wrap().gap(space::XS);
        for (i, (mode, name)) in [("system", "Windows setting"), ("manual", "My own…"), ("direct", "No proxy")].into_iter().enumerate() {
            let selected = mode == now;
            row = row.child(button(("proxy", i), name, p).when(i == 0, |d| d.track_focus(focus))
                .aria_selected(selected).px(space::SM).h(rems(2.))
                .when(selected, |d| d.bg(p.selection).text_color(p.accent).child(Icon::new(I::Check).size(icon::SM)))
                .child(name).on_click(cx.listener(move |v, _, window, cx| if !v.proxy.busy && (!selected || mode == "manual") { v.set_proxy_mode(mode, window, cx); })));
        }
        let row = row.child(button("test-proxy", "Test the connection", p).px(space::SM).h(rems(2.)).bg(p.content)
            .child(if self.proxy.busy { "Please wait…" } else { "Test" }).on_click(cx.listener(|v, _, _, cx| v.test_proxy(cx))));
        let address = self.proxy.now["url"].as_str().filter(|u| now == "manual" && !u.is_empty()).map(str::to_owned);
        v_flex().gap(space::XS).child(row)
            .children(address.map(|a| ty::BODY.apply(div()).truncate().child(a)))
            .children(self.proxy.tested.clone().map(|(ok, text)|
                ty::CAPTION.apply(div()).text_color(if ok { p.accent } else { p.danger }).child(text)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // (gpui has a `test` of its own)
    use core::prelude::v1::test;

    #[test]
    fn a_test_says_which_way_it_went() {
        assert_eq!(result(&json!({"ok":true,"elapsedMs":12,"effectiveProxy":"http://h:1"})), (true, "It works, through http://h:1 (12 ms).".into()));
        assert_eq!(result(&json!({"ok":true,"elapsedMs":3,"effectiveProxy":"direct"})).1, "It works, without a proxy (3 ms).");
        assert_eq!(result(&json!({"ok":false,"error":"refused"})), (false, "refused".into()));
    }
}
