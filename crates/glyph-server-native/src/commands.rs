//! Searchable reference generated from the same argument definitions as the parser.
use crate::{remote::Opts, Cli};
use clap::{Arg, Command, CommandFactory};
use serde::Serialize;

#[derive(Serialize)]
struct Argument {
    name: String,
    short: Option<char>,
    required: bool,
    takes_value: bool,
    multiple: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    choices: Vec<String>,
    help: String,
}

fn argument(a: &Arg) -> Argument {
    Argument {
        name: a
            .get_long()
            .map(|s| format!("--{s}"))
            .unwrap_or_else(|| a.get_id().to_string()),
        short: a.get_short(),
        required: a.is_required_set(),
        takes_value: a.get_action().takes_values(),
        multiple: a.get_num_args().is_some_and(|n| n.max_values() > 1),
        choices: a
            .get_possible_values()
            .into_iter()
            .filter(|v| !v.is_hide_set())
            .map(|v| v.get_name().to_owned())
            .collect(),
        help: a.get_help().map(ToString::to_string).unwrap_or_default(),
    }
}

#[derive(Serialize)]
struct Entry {
    path: String,
    about: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<String>,
    usage: String,
    arguments: Vec<Argument>,
}

fn collect(cmd: &Command, parent: &str, terms: &[String], out: &mut Vec<Entry>) {
    for sub in cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set() && s.get_name() != "help")
    {
        let path = format!("{parent} {}", sub.get_name());
        let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
        let arguments: Vec<_> = sub
            .get_arguments()
            .filter(|a| {
                !a.is_hide_set()
                    && !matches!(a.get_id().as_str(), "help" | "version")
                    && (!a.is_global_set() || a.get_id() == "server")
            })
            .map(argument)
            .collect();
        let details = sub.get_long_about().map(ToString::to_string).filter(|s| s != &about);
        let mut words = format!("{path} {about} {}", details.as_deref().unwrap_or_default());
        for arg in &arguments {
            words.push_str(&format!(" {} {} {}", arg.name, arg.help, arg.choices.join(" ")));
        }
        let words = words.to_lowercase();
        if terms.iter().all(|term| words.contains(term)) {
            let usage = sub.clone().render_usage().to_string();
            out.push(Entry {
                path: path.clone(),
                about,
                details,
                usage: usage.trim_start_matches("Usage: ").to_owned(),
                arguments,
            });
        }
        collect(sub, &path, terms, out);
    }
}

pub fn print(query: &[String], opts: Opts) {
    let mut cli = Cli::command();
    cli.build();
    let terms = query
        .iter()
        .flat_map(|q| q.split_whitespace())
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    let mut entries = Vec::new();
    collect(&cli, "glyph", &terms, &mut entries);
    if opts.json {
        let globals = cli
            .get_arguments()
            .filter(|a| a.is_global_set() && !a.is_hide_set())
            .map(argument)
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"), "global_options": globals, "commands": entries,
            })
        );
        return;
    }
    // Keep distinct commands like `remote status` and `remote update`. Show the short
    // forms of shared commands once, unless the search matched only their remote form.
    let paths = entries
        .iter()
        .map(|e| e.path.clone())
        .collect::<std::collections::HashSet<_>>();
    entries.retain(|e| {
        let Some(remote) = e.path.strip_prefix("glyph remote ") else {
            return true;
        };
        match remote.split_whitespace().next() {
            Some("login" | "logout" | "stats" | "accounts" | "logs") => !paths.contains(&format!("glyph {remote}")),
            Some("list") => !paths.contains("glyph servers"),
            _ => true,
        }
    });
    if entries.is_empty() {
        println!("No matching commands. Run `glyph commands` to list them all.");
    } else {
        let width = entries.iter().map(|e| e.path.len()).max().unwrap_or_default();
        for entry in entries {
            println!("{:width$}  {}", entry.path, entry.about);
        }
        println!("\nAdd --help to a command for its arguments, or use `glyph commands --json`.");
    }
}
