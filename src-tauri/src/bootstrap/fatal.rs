//! A start-up failure the app cannot run past, said where a person sees it.

use std::path::Path;

/// The text the dialog shows: `message`, and where the log is.
pub(crate) fn dialog_text(message: &str, log_dir: Option<&Path>) -> String {
    match log_dir {
        Some(dir) => format!("{message}\n\nThe log is in {}.", dir.display()),
        None => message.to_string(),
    }
}

/// Log `message`, show it in a blocking native message box, and exit.
///
/// On macOS and Windows the box is `rfd`'s, which draws on the calling (main)
/// thread, unlike the dialog plugin's `blocking_show`, which waits for the
/// main thread it is on. On Linux rfd queues its box on GLib's default
/// context, which tao's loop holds on the main thread, and waits: a
/// deadlock (review w80-1). There gtk draws it on the main thread, which
/// owns that context. A release build has no console, so without the box a
/// failure here was a panic text nobody read (review w24-3).
pub(crate) fn exit_with_message(message: &str, log_dir: Option<&Path>) -> ! {
    tracing::error!("[startup] {message}");
    show_box(&dialog_text(message, log_dir));
    std::process::exit(1)
}

const TITLE: &str = "Orbit Fleet cannot start";

#[cfg(not(target_os = "linux"))]
fn show_box(text: &str) {
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(TITLE)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

#[cfg(target_os = "linux")]
fn show_box(text: &str) {
    use gtk::prelude::*;
    if gtk::init().is_err() {
        return;
    }
    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Error,
        gtk::ButtonsType::Ok,
        text,
    );
    dialog.set_title(TITLE);
    dialog.run();
    dialog.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dialog_names_the_log_folder_when_there_is_one() {
        assert_eq!(
            dialog_text("no db", Some(Path::new("/x/logs"))),
            "no db\n\nThe log is in /x/logs."
        );
        assert_eq!(dialog_text("no db", None), "no db");
    }
}
