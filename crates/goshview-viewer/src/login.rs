//! A password saved for a computer and typed into it on request: at its login
//! screen, or in any password box there. The password is in the system's
//! keyring; the config file only says which addresses have one.

use std::sync::Arc;
use std::time::Duration;

use goshui::controls::{Field, Modal, ModalSize, Status};
use goshui::kit::{AppContext as _, Context, Window};

use crate::app::Goshview;
use crate::keyboard::strokes;

/// Between one key and the next: not long enough to be waited for, long enough
/// for a virtual machine to take every one.
const TYPE_PACE: Duration = Duration::from_millis(12);

impl Goshview {
    /// Types the password saved for the computer on screen, or asks for one to
    /// save.
    pub fn type_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session() else {
            return;
        };
        if session.is_typing() {
            return;
        }
        let (id, origin) = (session.id, session.origin.clone());
        if !self.config.logins.contains(&origin) {
            return self.ask_login(window, cx);
        }
        let system = Arc::clone(&self.system);
        let asked = origin.clone();
        // The keyring may stop to ask its owner to unlock it.
        let found = cx.background_spawn(async move { system.login(&asked) });
        cx.spawn_in(window, async move |this, cx| {
            let found = found.await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                // Another computer is on screen by now.
                _ if this.shown() != Some(id) => {}
                Ok(Some(password)) => this.type_out(id, &password, cx),
                // Removed from the keyring by other means.
                Ok(None) => {
                    this.config.logins.remove(&origin);
                    this.save_config(cx);
                    this.ask_login(window, cx);
                }
                Err(why) => {
                    let told = format!("Password not read: {why}");
                    this.tell(Status::Error, told, cx);
                }
            });
        })
        .detach();
    }

    fn type_out(&mut self, id: u64, password: &str, cx: &mut Context<Self>) {
        let strokes = strokes(password);
        let Some(session) = self.tab(id) else {
            return;
        };
        // What is held, by the keys that asked for this say, would change what
        // is typed.
        session.release_keys();
        session.typing = Some(cx.spawn(async move |this, cx| {
            for stroke in strokes {
                cx.background_executor().timer(TYPE_PACE).await;
                let sent = this.update(cx, |this, _| {
                    this.tab(id)
                        .map(|session| session.type_stroke(stroke))
                        .is_some()
                });
                if !matches!(sent, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(session) = this.tab(id) {
                    session.typed();
                }
                cx.notify();
            });
        }));
    }

    /// Asks for a password to save for the computer on screen.
    pub fn ask_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session() else {
            return;
        };
        let (origin, name) = (session.origin.clone(), session.name.clone());
        let title = if self.config.logins.contains(&origin) {
            "Change saved password"
        } else {
            "Save password"
        };
        let field = self.login_field.clone();
        field.update(cx, |state, cx| state.set_value("", window, cx));
        let (shown, cancelled) = (field.clone(), field.clone());
        let view = cx.weak_entity();
        Modal::new(title)
            .label(name)
            .size(ModalSize::Small)
            .body(move |_, _| {
                Field::password("Password to type on this computer", &shown)
                    .helper("Kept in your system's keyring.")
            })
            .confirm("Save", move |window, cx| {
                let password = field.read(cx).value().to_string();
                if password.is_empty() {
                    return false;
                }
                field.update(cx, |state, cx| state.set_value("", window, cx));
                let origin = origin.clone();
                let _ = view.update(cx, |this, cx| this.keep_login(origin, password, cx));
                true
            })
            .on_cancel(move |window, cx| {
                cancelled.update(cx, |state, cx| state.set_value("", window, cx));
                true
            })
            .open(window, cx);
    }

    fn keep_login(&mut self, origin: String, password: String, cx: &mut Context<Self>) {
        let system = Arc::clone(&self.system);
        let asked = origin.clone();
        let kept = cx.background_spawn(async move { system.keep_login(&asked, &password) });
        cx.spawn(async move |this, cx| {
            let kept = kept.await;
            let _ = this.update(cx, |this, cx| {
                match kept {
                    Ok(()) => {
                        this.config.logins.insert(origin);
                        this.save_config(cx);
                        this.tell(Status::Success, "Password saved", cx);
                    }
                    Err(why) => {
                        let told = format!("Password not saved: {why}");
                        this.tell(Status::Error, told, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Removes the password saved for the computer on screen.
    pub fn forget_login(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session() else {
            return;
        };
        let origin = session.origin.clone();
        let system = Arc::clone(&self.system);
        let asked = origin.clone();
        let forgotten = cx.background_spawn(async move { system.forget_login(&asked) });
        cx.spawn(async move |this, cx| {
            let forgotten = forgotten.await;
            let _ = this.update(cx, |this, cx| {
                match forgotten {
                    Ok(()) => {
                        this.config.logins.remove(&origin);
                        this.save_config(cx);
                        this.tell(Status::Success, "Forgot the saved password", cx);
                    }
                    Err(why) => {
                        let told = format!("Password not forgotten: {why}");
                        this.tell(Status::Error, told, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
