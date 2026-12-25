//! `glyph help` (the commands most people need), `glyph help all` (every
//! command) and the start page. Descriptions come from the parser, so they
//! are written only once.

use crate::ui::{accent, hint, muted, title};
use clap::Command;

/// (command, arguments shown behind it, part of the short help)
type Row = (&'static str, &'static str, bool);

const GROUPS: &[(&str, &[Row])] = &[
    ("Your own server", &[
        ("setup", "", true),
        ("serve", "", true),
        ("service", "install", true),
        ("doctor", "", true),
        ("access", "", false),
        ("companion", "on|off", false),
    ]),
    ("A running server", &[
        ("login", "<url>", true),
        ("status", "", true),
        ("logs", "", true),
        ("stats", "", false),
        ("servers", "", false),
        ("use", "<url>", false),
        ("logout", "", false),
    ]),
    ("Settings", &[
        ("config", "list|set", true),
        ("limits", "", true),
        ("keys", "", false),
        ("cache", "", false),
        ("mcp", "on|off", false),
        ("links", "list|set|hide", false),
    ]),
    ("People", &[
        ("accounts", "", true),
        ("ban", "", true),
        ("unban", "<target>", false),
        ("grace", "me|ip|account", false),
    ]),
    ("Versions", &[
        ("update", "", true),
        ("check", "", false),
        ("version", "", false),
    ]),
    ("Cloudflare", &[
        ("deploy", "", false),
        ("cloudflare", "", false),
    ]),
    ("Tools", &[
        ("commands", "<word>", false),
        ("completions", "<shell>", false),
        ("man", "", false),
    ]),
];

const OPTIONS: &[(&str, &str, bool)] = &[
    ("--server <url>", "Use this server for one command", true),
    ("--dry-run", "Show what would change, change nothing", true),
    ("-y, --yes", "Do not ask before changes", true),
    ("--json", "Output for scripts and AI agents", true),
    ("--config <file>", "Use this server.toml", false),
    ("--bind <address>", "Listen on this address", false),
    ("--no-color", "No colors (NO_COLOR works too)", false),
    ("-V, --version", "Show the version", false),
];

const COLUMN: usize = 21;

fn row(out: &mut String, name: &str, args: &str, about: &str) {
    let used = name.len() + if args.is_empty() { 0 } else { args.len() + 1 };
    let args = if args.is_empty() { String::new() } else { format!(" {}", muted(args)) };
    out.push_str(&format!("  {}{args}{}{about}\n", accent(name), " ".repeat(COLUMN.saturating_sub(used).max(2))));
}

/// The help text. `examples` closes the full version.
pub fn build(cmd: &Command, all: bool, examples: &str) -> String {
    let about = |name: &str| cmd.find_subcommand(name).and_then(|c| c.get_about()).map(ToString::to_string).unwrap_or_default();
    let mut out = format!(
        "{} {}\n\n{}\n  glyph <command> [options]\n",
        title(format!("glyph {}", env!("CARGO_PKG_VERSION"))),
        muted("run and manage Glyph servers"),
        title("Usage"),
    );
    for (name, rows) in GROUPS {
        let rows: Vec<_> = rows.iter().filter(|(_, _, common)| all || *common).collect();
        if rows.is_empty() {
            continue;
        }
        out.push_str(&format!("\n{}\n", title(name)));
        for (command, args, _) in rows {
            row(&mut out, command, args, &about(command));
        }
    }
    if all {
        // A command missing in GROUPS still shows up.
        let known = |name: &str| GROUPS.iter().any(|(_, rows)| rows.iter().any(|(c, _, _)| *c == name));
        let other: Vec<_> = cmd.get_subcommands().filter(|c| !c.is_hide_set() && c.get_name() != "help" && !known(c.get_name())).collect();
        if !other.is_empty() {
            out.push_str(&format!("\n{}\n", title("More")));
            for c in other {
                row(&mut out, c.get_name(), "", &about(c.get_name()));
            }
        }
    }
    out.push_str(&format!("\n{}\n", title("Options")));
    for (name, text, _) in OPTIONS.iter().filter(|(_, _, common)| all || *common) {
        row(&mut out, name, "", text);
    }
    if all {
        out.push('\n');
        out.push_str(examples);
    } else {
        out.push('\n');
        for line in ["`glyph help all`        every command, with examples", "`glyph help <command>`  one command in detail"] {
            out.push_str(&format!("{}\n", hint(line)));
        }
        out.push_str(&muted("Docs: https://docs.glyph.my/self-hosting/cli"));
    }
    out
}

/// `glyph` alone on a machine without a server: what to do first.
pub fn welcome(selected: Option<String>) {
    use anstream::println;
    println!("{}\n", title(format!("glyph {}", env!("CARGO_PKG_VERSION"))));
    let mut rows = String::new();
    match selected {
        Some(url) => {
            println!("Your selected server is {}.\n", accent(url));
            row(&mut rows, "glyph status", "", "Show it at a glance");
            row(&mut rows, "glyph accounts", "", "Find and manage accounts");
        }
        None => println!("No server is set up here yet.\n"),
    }
    row(&mut rows, "glyph setup", "", "Set up a server on this computer");
    row(&mut rows, "glyph login", "<url>", "Manage a server that already runs");
    row(&mut rows, "glyph serve", "", "Run a server now with default settings");
    row(&mut rows, "glyph help", "", "Show the most used commands");
    print_rows(&rows);
}

fn print_rows(rows: &str) {
    anstream::print!("{rows}");
}
