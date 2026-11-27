//! Entrypoint for the desktop proof launcher.
//!
//! One `GtkApplication` owns the resident process and forwards command-line
//! actions over the session bus. The palette is created once and retained.

mod app_catalog;
mod browser_bridge;
mod browser_protocol;
mod catalog;
mod catalog_forms;
mod catalog_store;
mod cli;
mod icon_discovery;
mod icon_http;
mod icons;
mod native_windows;
mod palette;
mod results;
mod x11_placement;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

use cli::Command;
use palette::{Palette, Probe};

/// Stable session-bus identity for single-instance command forwarding.
const APPLICATION_ID: &str = "io.github.gabrielmoran.TurboLauncher";
const TIMINGS_ENV: &str = "TURBO_LAUNCHER_TIMINGS";

struct Session {
    palette: Option<Palette>,
    probe: Option<Rc<Probe>>,
}

impl Session {
    fn new(probe: Option<Rc<Probe>>) -> Self {
        Self {
            palette: None,
            probe,
        }
    }

    fn ensure_palette(&mut self, application: &gtk::Application) -> &Palette {
        let probe = self.probe.clone();
        self.palette
            .get_or_insert_with(|| Palette::new(application, probe))
    }
}

fn dispatch(
    application: &gtk::Application,
    session: &RefCell<Session>,
    arguments: &[OsString],
) -> i32 {
    match cli::parse(arguments) {
        Ok(Command::StartHidden) => {
            session.borrow_mut().ensure_palette(application);
            0
        }
        Ok(Command::Present) => {
            let mut session = session.borrow_mut();
            let probe = session.probe.clone();
            if let Some(probe) = probe {
                probe.note_request();
            }
            session.ensure_palette(application).present();
            0
        }
        Ok(Command::Stop) => {
            application.quit();
            0
        }
        Err(_) => {
            eprintln!("{}", cli::USAGE);
            1
        }
    }
}

fn timings_probe() -> Option<Rc<Probe>> {
    let enabled = std::env::var_os(TIMINGS_ENV).as_deref() == Some(OsStr::new("1"));
    if enabled {
        Some(Rc::new(Probe::default()))
    } else {
        None
    }
}

fn main() -> glib::ExitCode {
    let application = gtk::Application::builder()
        .application_id(APPLICATION_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let session = RefCell::new(Session::new(timings_probe()));

    application.connect_command_line(move |application, command_line| {
        let arguments = command_line
            .arguments()
            .into_iter()
            .skip(1)
            .collect::<Vec<OsString>>();
        dispatch(application, &session, &arguments)
    });

    application.run()
}
