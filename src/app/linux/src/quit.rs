use crate::{app::App, i18n::gettext};
use adw::prelude::*;
use gtk::glib;
use std::rc::Rc;
use thufur_manager::{Request, session::Status};

impl App {
    pub fn quit(self: &Rc<Self>) {
        if self.closing.get() {
            return;
        }
        if !(self.manager.views().iter()).any(|view| view.state.status.active()) {
            self.application.quit();
            return;
        }
        let alert = adw::AlertDialog::new(
            Some(gettext("Quit Thufur?")),
            Some(gettext(
                "Save the state or shut down running virtual machines.",
            )),
        );
        alert.add_response("cancel", gettext("_Cancel"));
        alert.add_response("stop", gettext("Shut _Down and Quit"));
        alert.add_response("save", gettext("_Save State and Quit"));
        alert.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        alert.set_default_response(Some("save"));
        alert.set_close_response("cancel");
        let app = Rc::downgrade(self);
        alert.connect_response(None, move |_, response| {
            let Some(app) = app.upgrade() else {
                return;
            };
            match response {
                "save" => app.save_and_quit(),
                "stop" => app.stop_and_quit(),
                _ => {}
            }
        });
        alert.present(Some(&self.library.parent()));
    }

    pub fn save_and_quit(self: &Rc<Self>) {
        if self.closing.replace(true) {
            return;
        }
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            let mut ids = Vec::new();
            for view in app.manager.views() {
                let id = view.machine.config.id;
                match view.state.status {
                    Status::Starting | Status::Running | Status::Paused => {
                        if let Err(error) = app.ask(Request::SaveState { id }).await {
                            return app.quit_failed(&error);
                        }
                        ids.push(id);
                    }
                    Status::Saving => ids.push(id),
                    _ => {}
                }
            }
            match app.ask(Request::WaitSaved { ids }).await {
                Ok(_) => app.application.quit(),
                Err(error) => app.quit_failed(&error),
            }
        });
    }

    /// Keeps consoles open while shutting down so a guest prompt remains visible.
    fn stop_and_quit(self: &Rc<Self>) {
        if self.closing.replace(true) {
            return;
        }
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            let _ = app.ask(Request::Shutdown).await;
            app.application.quit();
        });
    }

    fn quit_failed(&self, error: &str) {
        self.closing.set(false);
        // Over the library, which a signal brings forward from behind a
        // console.
        self.library.present();
        self.library.alert_over(&self.library.window, error);
    }
}
