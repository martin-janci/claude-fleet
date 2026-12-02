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
/// The box is `rfd`'s, which is safe on the main thread (where `setup`
/// runs), unlike the dialog plugin's `blocking_show`, which waits for the
/// main thread it is on. A release build has no console, so without the box
/// a failure here was a panic text nobody read (review w24-3).
pub(crate) fn exit_with_message(message: &str, log_dir: Option<&Path>) -> ! {
    tracing::error!("[startup] {message}");
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Orbit Fleet cannot start")
        .set_description(dialog_text(message, log_dir))
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    std::process::exit(1)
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
