//! Translation of the released single-dash aliases into words Clap knows.
//!
//! `immortalctl -t api` signals a service without a subcommand, and the service
//! may have any name, also that of a subcommand. What a word means therefore
//! depends on its role: the value of an option, an alias, or a service. The
//! options that take a value are read from the Clap definition, so a new one
//! needs no change here.

use std::ffi::{OsStr, OsString};

use clap::Command;

/// Translate the aliases of a command line without a subcommand, and keep one
/// with a subcommand as it is.
///
/// A service named like a subcommand moves behind a final `--`, so Clap does
/// not take it for one, whatever options stand before or after it.
pub(super) fn translate(command: &Command, arguments: Vec<OsString>) -> Vec<OsString> {
    if has_subcommand(command, &arguments) {
        return arguments;
    }
    let mut translated = Vec::with_capacity(arguments.len().saturating_add(2));
    let mut services = Vec::new();
    let mut words = arguments.into_iter();
    translated.extend(words.next());
    while let Some(word) = words.next() {
        if word == OsStr::new("--") {
            services.extend(words.by_ref());
        } else if let Some(signal) = legacy_signal_name(&word) {
            translated.push(OsString::from("--legacy-signal"));
            translated.push(OsString::from(signal));
        } else if word == OsStr::new("-A") {
            translated.push(OsString::from("--color=never"));
        } else if word == OsStr::new("-v") {
            translated.push(OsString::from("--version"));
        } else if is_subcommand(command, &word) {
            services.push(word);
        } else {
            let valued = takes_value(command, &word);
            translated.push(word);
            if valued {
                translated.extend(words.next());
            }
        }
    }
    if !services.is_empty() {
        translated.push(OsString::from("--"));
        translated.append(&mut services);
    }
    translated
}

/// Whether a subcommand comes before any alias. Behind one, its name is a
/// service.
fn has_subcommand(command: &Command, arguments: &[OsString]) -> bool {
    let mut words = arguments.iter().skip(1);
    while let Some(word) = words.next() {
        if word == OsStr::new("--") || legacy_signal_name(word).is_some() {
            return false;
        }
        if is_subcommand(command, word) {
            return true;
        }
        if takes_value(command, word) {
            words.next();
        }
    }
    false
}

fn is_subcommand(command: &Command, word: &OsStr) -> bool {
    command
        .get_subcommands()
        .any(|subcommand| word == OsStr::new(subcommand.get_name()))
}

/// Whether the word after this one is its value. `--name=value` holds its own.
fn takes_value(command: &Command, word: &OsStr) -> bool {
    let Some(option) = word.to_str().and_then(|word| word.strip_prefix('-')) else {
        return false;
    };
    command
        .get_arguments()
        .filter(|argument| argument.get_action().takes_values())
        .any(|argument| {
            argument
                .get_long()
                .is_some_and(|long| option.strip_prefix('-') == Some(long))
                || argument
                    .get_short()
                    .is_some_and(|short| option.chars().eq([short]))
        })
}

/// Map a Go-era single-dash signal spelling onto its canonical signal name.
///
/// These aliases are accepted only when no subcommand is present. `-h` is
/// deliberately absent: it means help everywhere else, so accepting it as
/// `hup` silently signalled a production service whenever an operator asked
/// for usage. `immortalctl signal hup <service>` is the explicit spelling.
fn legacy_signal_name(argument: &OsStr) -> Option<&'static str> {
    match argument.to_str() {
        Some("-1") => Some("usr1"),
        Some("-2") => Some("usr2"),
        Some("-a") => Some("alrm"),
        Some("-c") => Some("cont"),
        Some("-i") => Some("int"),
        Some("-k") => Some("kill"),
        Some("-in") => Some("ttin"),
        Some("-ou") => Some("ttou"),
        Some("-q") => Some("quit"),
        Some("-s") => Some("stop"),
        Some("-t") => Some("term"),
        Some("-w") => Some("winch"),
        Some(_) | None => None,
    }
}
