//! `/plugins` and `/plugins/<id>`: the plugin catalog on the website, laid
//! out like the app's Settings > Plugins page. The page itself is static:
//! the visitor's browser loads the catalog straight from GitHub (the index of
//! glyphmusic/plugins and every repo with the topic `glyph-plugin`), the same
//! way the app does. Optional download counts come from the same origin.
//! "Install in Glyph" opens `glyph://plugin/<id>`.
//!
//! `/plugins/check` checks a plugin before it is published: the browser loads
//! the rules of the index CI (`scripts/manifest.mjs` of glyphmusic/plugins)
//! and runs them on a repo or a pasted `glyph-plugin.json`. A plugin with the
//! id `check` therefore has no page of its own here.

use crate::server::{Request, Response};
use crate::share::Lang;

const HTML: &str = include_str!("plugins.html");

/// Like the site's CSP, plus the two GitHub hosts the page reads. `blob:`
/// runs the plugin rules (`manifest.mjs`) the check page loads from GitHub.
const CSP: &str = "default-src 'none'; img-src 'self' data:; manifest-src 'self'; script-src 'unsafe-inline' blob:; connect-src 'self' https://api.github.com https://raw.githubusercontent.com; style-src 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Plugin ids as the app checks them (`glyph_core::plugins::valid_id`).
fn valid_id(id: &str) -> bool {
    (2..=40).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
        && !id.contains("--")
}

/// `path` without its trailing `/`.
pub fn owns(path: &str) -> bool {
    path == "/plugins" || path.strip_prefix("/plugins/").is_some_and(valid_id)
}

/// Texts, worded like the app's (`glyph/assets/i18n`, `plugins.*`).
const STRINGS: &[(&str, &str, &str)] = &[
    ("page_title", "Glyph plugins", "Glyph-Plugins"),
    ("page_desc", "Themes and extensions for Glyph, made by people on GitHub. Install them in the app with one click.", "Themes und Erweiterungen für Glyph, gemacht von Leuten auf GitHub. Mit einem Klick in der App installieren."),
    ("title", "Plugins", "Plugins"),
    ("sub", "Themes, extensions and more, made by people on GitHub.", "Themes, Erweiterungen und mehr, gemacht von Leuten auf GitHub."),
    ("download", "Download Glyph", "Glyph herunterladen"),
    ("catalog", "Plugin catalog", "Plugin-Katalog"),
    ("loading", "Loading from GitHub…", "Wird von GitHub geladen…"),
    ("source", "Loaded from GitHub in your browser.", "Direkt in deinem Browser von GitHub geladen."),
    ("partial", "GitHub was not fully reachable. Some entries may be missing.", "GitHub war nicht ganz erreichbar. Manche Einträge fehlen vielleicht."),
    ("error", "GitHub not reachable: {e}", "GitHub nicht erreichbar: {e}"),
    ("refresh", "Refresh", "Aktualisieren"),
    ("checked", "Listed", "Gelistet"),
    ("checked_desc", "Listed in glyphmusic/plugins. Each version was checked against the plugin rules (valid file, pinned version). That is no review of quality or safety.", "Steht in glyphmusic/plugins. Jede Version wurde gegen die Plugin-Regeln geprüft (gültige Datei, feste Version). Das ist keine Prüfung von Qualität oder Sicherheit."),
    ("community", "Community", "Community"),
    ("community_desc", "GitHub repositories with the topic glyph-plugin. They are not in the list, so only plugins without code (themes, texts) can be installed from here.", "GitHub-Repos mit dem Topic glyph-plugin. Sie stehen nicht in der Liste. Deshalb lassen sich von hier nur Plugins ohne Code (Themes, Texte) installieren."),
    ("none", "No listed plugins yet.", "Noch keine gelisteten Plugins."),
    ("risk_note", "Plugins are made by other people, not by Glyph. We don't review what they do and can't say whether a plugin is good or bad. You install them at your own risk.", "Plugins stammen von anderen Leuten, nicht von Glyph. Wir prüfen nicht, was sie tun, und können nicht sagen, ob ein Plugin gut oder schlecht ist. Du installierst sie auf eigenes Risiko."),
    ("risk_listed", "This plugin was made by {author}, not by Glyph. Being listed only means its file follows the plugin rules. It is no review of quality or safety. You install it at your own risk.", "Dieses Plugin ist von {author}, nicht von Glyph. Gelistet heißt nur, dass seine Datei den Plugin-Regeln entspricht. Das ist keine Prüfung von Qualität oder Sicherheit. Du installierst es auf eigenes Risiko."),
    ("risk_community", "This plugin was made by {author}, not by Glyph. It comes straight from a GitHub repository and nobody from Glyph has looked at it. You install it at your own risk.", "Dieses Plugin ist von {author}, nicht von Glyph. Es kommt direkt aus einem GitHub-Repo, und niemand von Glyph hat es sich angesehen. Du installierst es auf eigenes Risiko."),
    ("someone", "someone else", "jemand anderem"),
    ("none_community", "No repositories with the topic glyph-plugin yet.", "Noch keine Repos mit dem Topic glyph-plugin."),
    ("repo", "Open on GitHub", "Auf GitHub öffnen"),
    ("install", "Install in Glyph", "In Glyph installieren"),
    ("install_short", "Install", "Installieren"),
    ("opens", "Opens Glyph on this plugin, ready to install.", "Öffnet Glyph direkt auf diesem Plugin, bereit zum Installieren."),
    ("no_app", "No Glyph yet?", "Noch kein Glyph?"),
    ("unchecked", "unchecked", "ungeprüft"),
    ("back", "All plugins", "Alle Plugins"),
    ("not_found", "Plugin not found", "Plugin nicht gefunden"),
    ("not_found_desc", "No plugin called \u{201c}{id}\u{201d} is in the catalog right now.", "Ein Plugin namens \u{201e}{id}\u{201c} steht gerade nicht im Katalog."),
    ("kind_theme", "Theme", "Theme"),
    ("kind_extension", "Extension", "Erweiterung"),
    ("kind_code", "Runs code", "Führt Code aus"),
    ("needs_listing", "Plugins with code install only once they are listed in glyphmusic/plugins.", "Plugins mit Code lassen sich erst installieren, wenn sie in glyphmusic/plugins gelistet sind."),
    ("does", "What it does", "Was es tut"),
    ("does_desc", "Glyph shows this list again before you install.", "Glyph zeigt diese Liste vor dem Installieren noch einmal."),
    ("perm_code", "Runs its own code in Glyph's sandbox", "Führt eigenen Code in Glyphs Sandbox aus"),
    ("perm_playback", "Controls playback and the queue, and sees what plays", "Steuert die Wiedergabe und die Warteschlange und sieht, was läuft"),
    ("perm_library", "Reads and changes your playlists, likes, lyrics and listening stats", "Liest und ändert deine Playlists, Likes, Songtexte und Hörstatistiken"),
    ("perm_search", "Searches music", "Sucht Musik"),
    ("perm_settings", "Reads and changes Glyph's settings (never keys, passwords or the server address)", "Liest und ändert Glyphs Einstellungen (nie Schlüssel, Passwörter oder die Serveradresse)"),
    ("perm_audio", "Reads the audio spectrum and changes the local equalizer", "Liest das Audiospektrum und verändert den lokalen Equalizer"),
    ("perm_lyrics_provider", "Supplies lyrics for the current song on this device", "Stellt Songtexte für den aktuellen Song auf diesem Gerät bereit"),
    ("perm_network", "Contacts {host}", "Kontaktiert {host}"),
    ("does_settings", "Adds settings", "Fügt Einstellungen hinzu"),
    ("does_menus", "Adds to menus", "Ergänzt Menüs"),
    ("does_commands", "Adds commands and shortcuts", "Fügt Befehle und Tastenkürzel hinzu"),
    ("does_page", "Adds its own page", "Fügt eine eigene Seite hinzu"),
    ("does_strings", "Changes texts", "Ändert Texte"),
    ("does_hide", "Hides settings", "Blendet Einstellungen aus"),
    ("details", "Details", "Details"),
    ("details_desc", "From the plugin's glyph-plugin.json.", "Aus der glyph-plugin.json des Plugins."),
    ("version", "Version", "Version"),
    ("author", "Author", "Autor"),
    ("license", "License", "Lizenz"),
    ("min_app", "Needs Glyph", "Braucht Glyph"),
    ("source_row", "Source", "Quelle"),
    ("colours", "Colours", "Farben"),
    ("colours_desc", "The background of this page shows the theme's glow.", "Der Hintergrund dieser Seite zeigt den Glow des Themes."),
    ("accent", "Accent", "Akzent"),
    ("glow", "Glow", "Glow"),
    ("glow_desc", "Background glow while nothing plays, dark to bright.", "Hintergrund-Glow, solange nichts läuft, von dunkel nach hell."),
    ("base", "Background", "Hintergrund"),
    ("publish", "Make your own", "Eigenes Plugin"),
    ("publish_desc", "Put a glyph-plugin.json in a GitHub repository and give it the topic glyph-plugin. It then shows up under Community. To appear under Listed (needed for plugins with code), open a pull request on glyphmusic/plugins.", "Leg eine glyph-plugin.json in ein GitHub-Repo und gib ihm das Topic glyph-plugin. Dann erscheint es unter Community. Für Gelistet (nötig für Plugins mit Code) stellst du einen Pull Request an glyphmusic/plugins."),
    ("guide", "Guide", "Anleitung"),
    ("search", "Search plugins", "Plugins suchen"),
    ("sort_stars", "Most stars", "Meiste Sterne"),
    ("sort_updated", "Recently updated", "Zuletzt aktualisiert"),
    ("sort_name", "Name", "Name"),
    ("no_match", "No plugin matches \u{201c}{q}\u{201d}.", "Kein Plugin passt zu \u{201e}{q}\u{201c}."),
    ("none_match", "No matches here.", "Hier passt nichts."),
    ("stars", "GitHub stars", "GitHub-Sterne"),
    ("downloads", "Downloads", "Downloads"),
    ("downloads_desc", "Each synced account counts once per plugin, including previous installations. Local and unsynced installs are excluded.", "Jedes synchronisierte Konto zählt einmal pro Plugin, auch nach dem Entfernen. Lokale und nicht synchronisierte Installationen zählen nicht."),
    ("stars_desc", "Stars of the plugin's GitHub repository.", "Sterne des GitHub-Repos des Plugins."),
    ("updated", "Last updated", "Zuletzt aktualisiert"),
    ("more", "More", "Mehr"),
    ("check", "Check a plugin", "Plugin prüfen"),
    ("check_sub", "Check your plugin before you publish it, with the same rules as the list.", "Prüf dein Plugin vor dem Veröffentlichen, mit denselben Regeln wie die Liste."),
    ("check_title", "Check a plugin \u{b7} Glyph", "Plugin prüfen \u{b7} Glyph"),
    ("check_from", "Check from", "Prüfen aus"),
    ("check_repo", "GitHub repo", "GitHub-Repo"),
    ("check_file", "File", "Datei"),
    ("check_repo_label", "Repository", "Repo"),
    ("check_repo_desc", "A link like github.com/you/glyph-theme, or you/glyph-theme. Add the folder if the plugin is not at the top of the repo.", "Ein Link wie github.com/du/glyph-theme oder du/glyph-theme. Gib den Ordner an, wenn das Plugin nicht ganz oben im Repo liegt."),
    ("check_repo_ph", "github.com/you/glyph-theme", "github.com/du/glyph-theme"),
    ("check_path_ph", "Folder (optional)", "Ordner (optional)"),
    ("check_file_label", "glyph-plugin.json", "glyph-plugin.json"),
    ("check_file_desc", "Paste the file or drop it here. Code and look files are only checked from a repo.", "Füg die Datei ein oder zieh sie hierher. Code und Look-Dateien werden nur aus einem Repo geprüft."),
    ("check_file_ph", "Paste your glyph-plugin.json here", "Füg hier deine glyph-plugin.json ein"),
    ("check_run", "Check", "Prüfen"),
    ("check_running", "Checking\u{2026}", "Wird geprüft\u{2026}"),
    ("check_rules_fail", "The plugin rules could not be loaded from GitHub: {e}", "Die Plugin-Regeln ließen sich nicht von GitHub laden: {e}"),
    ("check_bad_repo", "That is no GitHub repository. Use a link like github.com/you/glyph-theme.", "Das ist kein GitHub-Repo. Nimm einen Link wie github.com/du/glyph-theme."),
    ("check_bad_path", "The folder may only use letters, digits, ., _, - and /.", "Der Ordner darf nur Buchstaben, Ziffern, ., _, - und / enthalten."),
    ("check_no_repo", "Repository not found. Is it public?", "Repo nicht gefunden. Ist es öffentlich?"),
    ("check_empty", "Paste a glyph-plugin.json first.", "Füg zuerst eine glyph-plugin.json ein."),
    ("check_ok", "Ready to publish", "Bereit zum Veröffentlichen"),
    ("check_ok_desc", "Everything follows the plugin rules.", "Alles entspricht den Plugin-Regeln."),
    ("check_bad", "Not ready yet", "Noch nicht bereit"),
    ("check_bad_desc", "Problems to fix: {n}. The texts come straight from the rules, in English.", "Zu behebende Probleme: {n}. Die Texte kommen direkt aus den Regeln, auf Englisch."),
    ("check_steps", "Checks", "Prüfungen"),
    ("check_steps_desc", "The same checks the list runs on a pull request.", "Dieselben Prüfungen, die die Liste bei einem Pull Request macht."),
    ("check_problems", "Problems", "Probleme"),
    ("check_problems_desc", "Fix these in your repository, push, and check again.", "Behebe das in deinem Repo, pushe und prüf noch einmal."),
    ("step_file", "glyph-plugin.json found", "glyph-plugin.json gefunden"),
    ("step_json", "Valid JSON", "Gültiges JSON"),
    ("step_rules", "Follows the plugin rules", "Entspricht den Plugin-Regeln"),
    ("step_code", "Code (.wasm)", "Code (.wasm)"),
    ("step_look", "Look files", "Look-Dateien"),
    ("step_topic", "Topic glyph-plugin", "Topic glyph-plugin"),
    ("step_topic_desc", "With this topic, the plugin shows up under Community.", "Mit diesem Topic erscheint das Plugin unter Community."),
    ("step_listed", "Free id", "Freie ID"),
    ("step_listed_desc", "No other listed plugin uses this id.", "Kein anderes gelistetes Plugin nutzt diese ID."),
    ("res_ok", "Passed", "Bestanden"),
    ("res_fail", "Failed", "Nicht bestanden"),
    ("res_skip", "Not checked", "Nicht geprüft"),
    ("res_none", "None", "Keine"),
    ("res_missing", "Missing", "Fehlt"),
    ("res_listed", "Listed already", "Schon gelistet"),
    ("topic_missing", "Add the topic glyph-plugin to the repository (About > Topics on GitHub).", "Gib dem Repo das Topic glyph-plugin (auf GitHub unter About > Topics)."),
    ("id_taken", "The id {id} is already listed for another repository. Pick another id.", "Die ID {id} ist schon für ein anderes Repo gelistet. Nimm eine andere ID."),
    ("check_commit", "Checked commit", "Geprüfter Commit"),
    ("submit", "Submit to the list", "Für die Liste einreichen"),
    ("submit_update", "Update in the list", "In der Liste aktualisieren"),
    ("submit_desc", "Opens GitHub with the file plugins/{id}.json for this commit, ready for a pull request on glyphmusic/plugins.", "Öffnet GitHub mit der Datei plugins/{id}.json für diesen Commit, bereit für einen Pull Request an glyphmusic/plugins."),
    ("submit_file_note", "To submit it, check the plugin from its repository.", "Zum Einreichen prüf das Plugin aus seinem Repo."),
    ("preview", "Preview", "Vorschau"),
    ("preview_desc", "How the plugin shows up in the list.", "So erscheint das Plugin in der Liste."),
];

/// The app's own Glyph icons the page draws (same files as `glyph-apps/assets/icons/ui`).
const ICONS: &[(&str, &str)] = &[
    ("info", r#"<path fill="currentColor" stroke="none" fill-rule="evenodd" d="M12 2.2a9.8 9.8 0 1 0 0 19.6 9.8 9.8 0 0 0 0-19.6Zm0 4.6a1.15 1.15 0 1 1 0 2.3 1.15 1.15 0 0 1 0-2.3Zm1 9.5a1 1 0 1 1-2 0v-4.8a1 1 0 1 1 2 0Z"/>"#),
    ("github", r#"<path d="M9 21.5v-3.2c0-1 .3-1.8.9-2.5C7 15.4 4.5 14 4.5 10.3c0-1.3.4-2.4 1.2-3.3-.3-1-.2-2.3.3-3.5 1.3 0 2.5.7 3.4 1.5a10 10 0 0 1 5.2 0c.9-.8 2.1-1.5 3.4-1.5.5 1.2.6 2.5.3 3.5.8.9 1.2 2 1.2 3.3 0 3.7-2.5 5.1-5.4 5.5.6.7.9 1.5.9 2.5v3.2"/><path d="M9 18.5c-3 .9-4-.9-5-1.8"/>"#),
    ("external-link", r#"<path d="M11.5 12.5L18.17 5.83"/><path fill="currentColor" d="M20.95 4.3L20.84 7.15Q20.79 8.44 19.87 7.53L16.47 4.13Q15.56 3.21 16.85 3.16L19.7 3.05Q21 3 20.95 4.3Z"/><path d="M18 14v3a4 4 0 0 1-4 4H7a4 4 0 0 1-4-4v-7a4 4 0 0 1 4-4h3"/>"#),
    ("chevron-left", r#"<path d="M14.5 6.5L10.56 10.44Q9 12 10.56 13.56L14.5 17.5"/>"#),
    ("chevron-right", r#"<path d="M9.5 6.5L13.44 10.44Q15 12 13.44 13.56L9.5 17.5"/>"#),
    ("download", r#"<path d="M12 3L12 11.3"/><path fill="currentColor" d="M11.13 14.54L9.07 12.26Q8.2 11.3 9.5 11.3L14.5 11.3Q15.8 11.3 14.93 12.26L12.87 14.54Q12 15.5 11.13 14.54Z"/><path d="M3.5 15.5V17a4 4 0 0 0 4 4h9a4 4 0 0 0 4-4v-1.5"/>"#),
    ("book-open", r#"<path fill="currentColor" stroke="none" d="M2.5 5.5a2 2 0 0 1 2-2H8a4 4 0 0 1 3.3 1.7V20a3.5 3.5 0 0 0-2.8-1.4H4.5a2 2 0 0 1-2-2Z"/><path fill="currentColor" stroke="none" d="M21.5 5.5a2 2 0 0 0-2-2H16a4 4 0 0 0-3.3 1.7V20a3.5 3.5 0 0 1 2.8-1.4h4a2 2 0 0 0 2-2Z"/>"#),
    ("search", r#"<path fill="currentColor" stroke="none" fill-rule="evenodd" d="M10.5 3a7.5 7.5 0 1 0 0 15 7.5 7.5 0 0 0 0-15Zm1.4 3.1a.95.95 0 0 0-.3 1.88 2.65 2.65 0 0 1 1.92 1.92.95.95 0 1 0 1.84-.48 4.55 4.55 0 0 0-3.3-3.3.95.95 0 0 0-.16-.02Z"/><path stroke-width="2.6" d="M15.6 15.6L20.5 20.5"/>"#),
    ("puzzle", r#"<path fill="currentColor" stroke="none" d="M2.5 9.5a3 3 0 0 1 3-3h1.7a.8.8 0 0 0 .72-1.14 2.55 2.55 0 1 1 4.66 0 .8.8 0 0 0 .72 1.14H15a3 3 0 0 1 3 3v1.7a.8.8 0 0 0 1.14.72 2.55 2.55 0 1 1 0 4.66.8.8 0 0 0-1.14.72V19a3 3 0 0 1-3 3H5.5a3 3 0 0 1-3-3Z"/>"#),
];

fn svg(body: &str) -> String {
    format!(r#"<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{body}</svg>"#)
}

/// JSON for an inline `<script>`: `<` escaped so no text can close the tag.
fn script_json(v: &serde_json::Value) -> String {
    v.to_string().replace('<', "\\u003c")
}

/// Escapes text for HTML content and attribute values.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn handle(req: &Request) -> Response {
    let l = crate::share::lang(req.header("accept-language"));
    let pick = |en: &'static str, de: &'static str| if l == Lang::De { de } else { en };
    let strings: serde_json::Map<String, serde_json::Value> = STRINGS.iter().map(|(k, en, de)| (k.to_string(), pick(en, de).into())).collect();
    let icons: serde_json::Map<String, serde_json::Value> = ICONS.iter().map(|(k, body)| (k.to_string(), svg(body).into())).collect();
    let mut html = crate::site::panel_page(HTML, "plugins", "", &crate::site::docs_url())
        .replace("/*GLOW*/", crate::share::GLOW_JS)
        .replace("/*STRINGS*/", &script_json(&serde_json::Value::Object(strings)))
        .replace("/*ICONS*/", &script_json(&serde_json::Value::Object(icons)))
        .replace("{{lang}}", l.code())
        .replace("{{canonical}}", &esc(&format!("{}{}", crate::site::main_origin(), req.path.trim_end_matches('/'))))
        .replace("{{all}}", &esc(pick("All plugins", "Alle Plugins")));
    for key in ["page_title", "page_desc", "title", "sub", "checked", "community", "more", "publish", "check"] {
        let (_, en, de) = STRINGS.iter().find(|s| s.0 == key).expect("string");
        html = html.replace(&format!("{{{{{key}}}}}"), &esc(pick(en, de)));
    }
    crate::share::localized(crate::site::html_response_csp(200, html, "public, max-age=300", CSP, false), l)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;
    use crate::testutil::*;
    use crate::traits::Method;
    use futures::executor::block_on;

    #[test]
    fn plugin_pages() {
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let get = |p: &str, lang: &str| Request::new(Method::Get, p, vec![("accept-language".into(), lang.into())], vec![], Some("1.2.3.4".into()));
        for path in ["/plugins", "/plugins/", "/plugins/sakura", "/plugins/check"] {
            let r = block_on(s.handle(get(path, "en")));
            assert_eq!(r.status, 200, "{path}");
            let html = String::from_utf8_lossy(r.bytes().unwrap()).to_string();
            assert!(html.contains("glyph://plugin/") && html.contains("function glyphGlow") && html.contains("Install in Glyph"));
            assert!(!html.contains("/*PANEL*/") && !html.contains("/*STRINGS*/") && !html.contains("{{") && !html.contains("<!--TITLEBAR-->"));
            let csp = r.headers.iter().find(|(k, _)| k == "content-security-policy").map(|(_, v)| v.clone()).unwrap();
            assert!(csp.contains("https://raw.githubusercontent.com") && csp.contains("https://api.github.com") && csp.contains("blob:"));
        }
        let de = String::from_utf8_lossy(block_on(s.handle(get("/plugins", "de-DE"))).bytes().unwrap()).to_string();
        assert!(de.contains("In Glyph installieren") && de.contains("Plugin prüfen") && de.contains(r#"<html lang="de">"#));
        assert!(!owns("/plugins/Bad_Id") && !owns("/plugins/a/b") && owns("/plugins/lo-fi-2"));
        assert_eq!(block_on(s.handle(get("/plugins/../etc", "en"))).status, 404);
    }
}
