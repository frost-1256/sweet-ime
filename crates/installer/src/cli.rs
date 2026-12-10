//! Command-line options for unattended installs (winget and other package
//! managers) and the exit codes the setup reports.

use std::path::PathBuf;

/// Finished without errors.
pub const EXIT_OK: i32 = 0;
/// A step failed. The log (`--log`) has the details.
pub const EXIT_FAILED: i32 = 1;
/// The user cancelled the setup or declined the administrator prompt
/// (`ERROR_CANCELLED`).
pub const EXIT_CANCELLED: i32 = 1223;

/// How much of the setup window to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ui {
    /// The usual window that waits for the user.
    Interactive,
    /// The window starts right away and closes when done (`--passive`).
    Passive,
    /// No window at all (`--silent`).
    Silent,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub ui: Ui,
    pub uninstall: bool,
    pub update: bool,
    pub preview: bool,
    pub no_keyboard: bool,
    pub no_shortcut: bool,
    pub model: bool,
    pub remove_data: bool,
    pub log: Option<PathBuf>,
    pub ready_event: Option<String>,
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a.eq_ignore_ascii_case(flag))
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
        .filter(|p| !p.is_empty() && !p.starts_with("--"))
}

impl Options {
    /// Parses the arguments after the program name. Unknown arguments are
    /// ignored so a newer settings app can pass options to an older setup.
    pub fn parse(args: &[String]) -> Self {
        let has = |name: &str| args.iter().any(|a| a.eq_ignore_ascii_case(name));
        let ui = if has("--silent") {
            Ui::Silent
        } else if has("--passive") {
            Ui::Passive
        } else {
            Ui::Interactive
        };
        let uninstall = has("--uninstall");
        let log = flag_value(args, "--log").map(PathBuf::from);
        let ready_event = flag_value(args, "--ready-event").map(str::to_string);
        Self {
            ui,
            uninstall,
            update: !uninstall && has("--update"),
            preview: has("--preview"),
            no_keyboard: has("--no-keyboard"),
            no_shortcut: has("--no-shortcut"),
            model: has("--model"),
            remove_data: has("--remove-data"),
            log,
            ready_event,
        }
    }
}

/// The arguments for the elevated run. `--log <path>` and
/// `--ready-event <name>` are dropped: both refer to pre-elevation handles
/// or paths chosen before the administrator prompt. The unelevated process
/// keeps its own log and signals readiness before elevating.
pub fn elevated_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i].eq_ignore_ascii_case("--log") || args[i].eq_ignore_ascii_case("--ready-event") {
            // Only a value that `Options::parse` accepts as the option value
            // is dropped. A bare `--log --silent` keeps `--silent`.
            let has_path = args
                .get(i + 1)
                .is_some_and(|p| !p.is_empty() && !p.starts_with("--"));
            i += if has_path { 2 } else { 1 };
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

/// Joins arguments into one command line that `CommandLineToArgvW` (and
/// Rust's `std::env::args`) splits back into the same arguments.
pub fn command_line(args: &[String]) -> String {
    args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}

fn quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Escape the backslashes before a quote, then the quote.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote must be doubled.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_arguments_show_the_interactive_installer() {
        let o = Options::parse(&[]);
        assert_eq!(o.ui, Ui::Interactive);
        assert!(!o.uninstall && !o.update && !o.preview && !o.model && !o.remove_data);
        assert!(!o.no_keyboard && !o.no_shortcut);
        assert_eq!(o.log, None);
        assert_eq!(o.ready_event, None);
    }

    #[test]
    fn silent_wins_over_passive() {
        assert_eq!(Options::parse(&args(&["--passive"])).ui, Ui::Passive);
        assert_eq!(
            Options::parse(&args(&["--passive", "--silent"])).ui,
            Ui::Silent
        );
        assert_eq!(Options::parse(&args(&["--SILENT"])).ui, Ui::Silent);
    }

    #[test]
    fn install_options_and_log_path_are_read() {
        let o = Options::parse(&args(&[
            "--silent",
            "--no-keyboard",
            "--no-shortcut",
            "--model",
            "--log",
            r"C:\Temp\winget log\setup.log",
        ]));
        assert!(o.no_keyboard && o.no_shortcut && o.model);
        assert_eq!(o.log, Some(PathBuf::from(r"C:\Temp\winget log\setup.log")));
    }

    #[test]
    fn log_without_a_path_is_ignored() {
        assert_eq!(Options::parse(&args(&["--log"])).log, None);
        assert_eq!(Options::parse(&args(&["--log", "--silent"])).log, None);
    }

    #[test]
    fn elevated_arguments_drop_the_log_path() {
        let got = elevated_args(&args(&[
            "--silent",
            "--log",
            r"C:\Temp\winget log\setup.log",
            "--update",
        ]));
        assert_eq!(got, args(&["--silent", "--update"]));
        assert!(elevated_args(&args(&["--log"])).is_empty());
        // A bare --log must not swallow the next option.
        assert_eq!(
            elevated_args(&args(&["--log", "--silent"])),
            args(&["--silent"])
        );
        assert_eq!(
            elevated_args(&args(&[
                "--ready-event",
                "Local\\SweetSetupReady",
                "--update",
            ])),
            args(&["--update"])
        );
        assert_eq!(
            Options::parse(&args(&["--ready-event", "Local\\SweetSetupReady"]))
                .ready_event
                .as_deref(),
            Some("Local\\SweetSetupReady")
        );
    }

    #[test]
    fn uninstall_overrides_update() {
        let o = Options::parse(&args(&["--uninstall", "--update", "--remove-data"]));
        assert!(o.uninstall && !o.update && o.remove_data);
    }

    #[test]
    fn command_line_round_trips_through_the_windows_rules() {
        let cases = [
            "--silent",
            r"C:\Program Files\x",
            r"C:\dir with space\",
            r#"say "hi""#,
            r#"a\"b"#,
            "",
        ];
        let line = command_line(&args(&cases));
        assert_eq!(split_like_windows(&line), cases);
    }

    /// The parsing rules of `CommandLineToArgvW` for arguments after the
    /// program name.
    fn split_like_windows(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut chars = line.chars().peekable();
        loop {
            while chars.peek() == Some(&' ') {
                chars.next();
            }
            if chars.peek().is_none() {
                return out;
            }
            let mut arg = String::new();
            let mut quoted = false;
            loop {
                let mut backslashes = 0;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    backslashes += 1;
                }
                match chars.peek() {
                    Some('"') => {
                        arg.extend(std::iter::repeat_n('\\', backslashes / 2));
                        chars.next();
                        if backslashes % 2 == 1 {
                            arg.push('"');
                        } else {
                            quoted = !quoted;
                        }
                    }
                    Some(' ') if !quoted => {
                        arg.extend(std::iter::repeat_n('\\', backslashes));
                        break;
                    }
                    Some(&c) => {
                        arg.extend(std::iter::repeat_n('\\', backslashes));
                        arg.push(c);
                        chars.next();
                    }
                    None => {
                        arg.extend(std::iter::repeat_n('\\', backslashes));
                        break;
                    }
                }
            }
            out.push(arg);
        }
    }
}
