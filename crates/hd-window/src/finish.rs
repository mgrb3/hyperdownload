//! "When finished": the computer sleeps, hibernates or shuts down when the downloads that ran are done. It counts down first and
//! can be stopped, and it works while this window is open.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui::*;
use rf_ui::{FluentBuilder as _, Icon, IconName as I, h_flex, v_flex};
use rf_ui::tokens::{self, icon, space};

use crate::downloads::Downloads;
use crate::model::{Filter, Row};
use crate::view::button;

const WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum After {
    #[default]
    Nothing, Sleep, Hibernate, ShutDown,
}

impl After {
    fn label(self) -> &'static str {
        match self { Self::Nothing => "Do nothing", Self::Sleep => "Sleep", Self::Hibernate => "Hibernate", Self::ShutDown => "Shut down" }
    }
}

#[derive(Default)]
pub struct Finish {
    pub after: After,
    /// The downloads that ran since it was chosen.
    ran: HashSet<String>,
    due: Option<Instant>,
}

impl Finish {
    /// The engine does not answer: nothing is known to be finished. The choice stays, a countdown starts anew.
    pub fn hold(&mut self) { self.due = None; }

    /// Whether all that ran is done. A paused one, or only failed ones, is not done: the computer stays on.
    fn done(&mut self, rows: &[Row]) -> bool {
        self.ran.retain(|gid| rows.iter().any(|r| &r.gid == gid));
        let mut running = false;
        for r in rows.iter().filter(|r| matches!(r.state, Filter::Downloading | Filter::Queued)) {
            running = true;
            self.ran.insert(r.gid.clone());
        }
        let mut ended = rows.iter().filter(|r| self.ran.contains(&r.gid));
        !running && ended.clone().all(|r| r.state != Filter::Paused) && ended.any(|r| r.group() == Filter::Finished)
    }

    /// Called with every new list. The action when its time has come.
    fn look(&mut self, rows: &[Row], now: Instant) -> Option<After> {
        if self.after == After::Nothing || !self.done(rows) {
            self.due = None;
            return None;
        }
        if now < *self.due.get_or_insert(now + WAIT) { return None; }
        let after = self.after;
        *self = Self::default();
        Some(after)
    }
}

impl Downloads {
    pub fn follow_finish(&mut self, cx: &mut Context<Self>) {
        let was = self.finish.due.is_some();
        if self.moving.is_none() && let Some(after) = self.finish.look(&self.state.rows, Instant::now()) {
            cx.spawn(async move |this, cx| {
                if let Err(e) = cx.background_spawn(async move { perform(after) }).await {
                    let _ = this.update(cx, |v, cx| { v.error = Some(e); cx.notify(); });
                }
            }).detach();
        }
        if was || self.finish.due.is_some() { cx.notify(); }
    }

    pub fn stop_finish(&mut self) { self.finish = Finish::default(); }

    pub fn finish_button(&self, text: bool, cx: &Context<Self>) -> Stateful<Div> {
        let p = self.look.palette;
        let on = self.finish.after != After::Nothing;
        button("when-finished", "When finished: sleep, hibernate or shut down. Works while this window is open.", p)
            .h(rems(1.625)).px(space::XS).aria_selected(on)
            .when(on, |d| d.bg(p.selection).text_color(p.accent).border_color(p.accent.opacity(0.6)))
            .child(Icon::new(I::Power).size(icon::SM))
            .when(text || on, |d| d.child(if on { self.finish.after.label() } else { "When finished" }))
            .on_click(cx.listener(|v, e: &ClickEvent, _, cx| { v.finish_menu = Some(e.position()); cx.notify(); }))
    }

    pub fn finish_choices(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let at = self.finish_menu?;
        let p = self.look.palette;
        let mut menu = tokens::raised(v_flex()).id("finish-menu").occlude().p(space::XS).w(rems(12.))
            .bg(p.card).border_color(p.border)
            .on_mouse_down_out(cx.listener(|v, _, _, cx| { v.finish_menu = None; cx.notify(); }));
        for after in [After::Nothing, After::Sleep, After::Hibernate, After::ShutDown] {
            if after == After::Hibernate && !hibernates() { continue; }
            menu = menu.child(button(after.label(), after.label(), p).justify_start().px(space::SM).h(rems(2.))
                .child(div().flex_1().child(after.label()))
                .when(self.finish.after == after, |d| d.child(Icon::new(I::Check).size(icon::MD).text_color(p.accent)))
                .on_click(cx.listener(move |v, _, window, cx| {
                    v.finish = Finish { after, ..Default::default() };
                    v.finish_menu = None;
                    v.focus.focus(window, cx);
                    v.follow_finish(cx);
                    cx.notify();
                })));
        }
        // (above the button: it was pushed up from the window's edge until "Shut down" lay under the pointer, and a double click chose it)
        let above = point(at.x, at.y - px(24.));
        Some(anchored().anchor(Anchor::BottomLeft).position(above).snap_to_window_with_margin(px(8.)).child(menu).into_any_element())
    }

    pub fn finish_banner(&self, cx: &Context<Self>) -> Option<Div> {
        let p = self.look.palette;
        let left = self.finish.due?.saturating_duration_since(Instant::now()).as_secs();
        Some(h_flex().flex_none().gap(space::SM).px(space::MD).py(space::XS).bg(p.card)
            .child(Icon::new(I::Power).size(icon::MD).text_color(p.accent))
            .child(div().flex_1().truncate().child(format!("The downloads are finished. {} in {left} s.", self.finish.after.label())))
            .child(button("stop-finish", "Cancel", p).px(space::SM).h(rems(2.)).text_color(p.accent).child("Cancel")
                .on_click(cx.listener(|v, _, _, cx| { v.stop_finish(); cx.notify(); }))))
    }
}

#[cfg(windows)]
fn hibernates() -> bool {
    use windows::Win32::System::Power::{GetPwrCapabilities, SYSTEM_POWER_CAPABILITIES};
    let mut caps = SYSTEM_POWER_CAPABILITIES::default();
    (unsafe { GetPwrCapabilities(&mut caps) }) && caps.SystemS4 && caps.HiberFilePresent
}

#[cfg(windows)]
fn perform(after: After) -> Result<(), String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, LUID, WPARAM};
    use windows::Win32::Security::{AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY};
    use windows::Win32::System::Power::{GetPwrCapabilities, SYSTEM_POWER_CAPABILITIES, SetSuspendState};
    use windows::Win32::System::Shutdown::{EWX_SHUTDOWN, EXIT_WINDOWS_FLAGS, ExitWindowsEx, SHUTDOWN_REASON};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, SC_MONITORPOWER, SendMessageW, WM_SYSCOMMAND,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP};
    use windows::core::w;
    let run = || -> windows::core::Result<bool> { unsafe {
        let mut caps = SYSTEM_POWER_CAPABILITIES::default();
        // A PC with Modern Standby only refuses SetSuspendState: there the display going off is what starts sleep.
        if after == After::Sleep && GetPwrCapabilities(&mut caps) && caps.AoAc && !caps.SystemS1 && !caps.SystemS2 && !caps.SystemS3 {
            let window = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("STATIC"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, None, None)?;
            SendMessageW(window, WM_SYSCOMMAND, Some(WPARAM(SC_MONITORPOWER as usize)), Some(LPARAM(2)));
            let _ = DestroyWindow(window);
            return Ok(true);
        }
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)?;
        let mut luid = LUID::default();
        let allowed = LookupPrivilegeValueW(None, w!("SeShutdownPrivilege"), &mut luid).and_then(|_| {
            let tp = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }] };
            AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None)
        });
        let _ = CloseHandle(token);
        allowed?;
        Ok(match after {
            After::Nothing => true,
            After::Sleep => SetSuspendState(false, false, false),
            After::Hibernate => SetSuspendState(true, false, false),
            // (0x0040_0000: with fast start-up where it is on, as Windows' own button does; 0x8000_0000: planned)
            After::ShutDown => { ExitWindowsEx(EXIT_WINDOWS_FLAGS(EWX_SHUTDOWN.0 | 0x0040_0000), SHUTDOWN_REASON(0x8000_0000))?; true }
        })
    } };
    match run() {
        Ok(true) => Ok(()),
        _ => Err(format!("Windows refused to {}.", after.label().to_lowercase())),
    }
}

#[cfg(not(windows))]
fn hibernates() -> bool { false }

#[cfg(not(windows))]
fn perform(after: After) -> Result<(), String> { Err(format!("{} needs Windows.", after.label())) }

#[cfg(test)]
mod tests {
    use super::*;
    // (gpui has a `test` of its own)
    use core::prelude::v1::test;
    use crate::model::Snapshot;
    use serde_json::json;

    fn rows(states: &[(&str, &str)]) -> Vec<Row> {
        let list: Vec<_> = states.iter().map(|(gid, s)| json!({"gid":gid,"status":s,"files":[{"path":"a"}]})).collect();
        Snapshot::parse(&json!({"downloads":list,"options":{}})).unwrap().rows
    }

    #[test]
    fn it_waits_for_everything_that_ran_and_counts_down() {
        let mut f = Finish { after: After::ShutDown, ..Default::default() };
        let t = Instant::now();
        // finished before it was chosen: nothing ran, nothing happens
        assert_eq!(f.look(&rows(&[("a", "complete")]), t), None);
        assert!(f.due.is_none());
        f.look(&rows(&[("a", "complete"), ("b", "active"), ("c", "waiting")]), t);
        f.look(&rows(&[("b", "complete"), ("c", "active")]), t);
        assert!(f.due.is_none());
        assert_eq!(f.look(&rows(&[("b", "complete"), ("c", "error")]), t), None);
        assert!(f.due.is_some());
        assert_eq!(f.look(&rows(&[("b", "complete"), ("c", "error")]), t + WAIT / 2), None);
        // a new download stops the countdown
        f.look(&rows(&[("b", "complete"), ("d", "active")]), t + WAIT / 2);
        assert!(f.due.is_none());
        assert_eq!(f.look(&rows(&[("b", "complete"), ("d", "complete")]), t + WAIT), None);
        assert_eq!(f.look(&rows(&[("b", "complete"), ("d", "complete")]), t + WAIT * 2), Some(After::ShutDown));
        // once only
        assert_eq!(f.look(&rows(&[("b", "complete")]), t + WAIT * 9), None);
    }

    #[test]
    fn paused_failed_or_removed_downloads_keep_the_computer_on() {
        let t = Instant::now();
        for end in [&[("a", "paused")][..], &[("a", "error")], &[], &[("b", "complete")]] {
            let mut f = Finish { after: After::Sleep, ..Default::default() };
            f.look(&rows(&[("a", "active")]), t);
            f.look(&rows(end), t);
            assert!(f.due.is_none(), "{end:?}");
        }
    }
}
