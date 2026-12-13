//! The browser's way in after the first one (BT-006 FR-12; Issue #240).
//!
//! A page is let in with the token once — in its address, or in the gate's
//! form — and the browser is given a cookie. From then on the cookie lets
//! that browser in: after a reload, in a new tab, after the browser was
//! started again. The token itself stays out of the address, out of the
//! browser's storage and out of the page's reach (`HttpOnly`).
//!
//! What the cookie holds is not the token but a digest of it: another
//! token in the config makes every cookie given before worthless, and the
//! cookie does not say the token to whoever reads the browser's cookie
//! file.
//!
//! A cookie is sent by the browser on its own, also for a request another
//! site's page makes. So it counts only for a request that this server's
//! own page made — or that the user made by opening the address
//! ([`from_own_page`]). `Authorization` and `?token=` are as they were:
//! whoever knows the token is let in from anywhere.
//!
//! One limit that is in the nature of cookies: they belong to a host name,
//! not to a port. Another server on the same host name — something else
//! that listens on this machine — is sent this cookie by the browser when
//! the user opens it there, and could come here with it.

use axum::http::{header, HeaderMap, Method};
use sha2::{Digest, Sha256};

/// How long the browser keeps the cookie: the longest browsers keep one.
const MAX_AGE_SECONDS: u64 = 400 * 24 * 60 * 60;

/// The cookie's name. With the port: a browser keeps one set of cookies
/// for a host name, whatever the port, and two of these servers on one
/// machine must not take each other's.
pub fn cookie_name(port: u16) -> String {
    format!("bt_auth_{port}")
}

/// What the cookie holds for this token.
pub fn cookie_value(token: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"browser-terminal cookie v1\n");
    digest.update(token.as_bytes());
    digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The `Set-Cookie` line that lets this browser in from now on.
pub fn set_cookie(port: u16, token: &str) -> String {
    // Lax: sent when the user follows a link to the page from elsewhere,
    // not with what another site's page asks for by itself.
    format!("{}={}; Path=/; Max-Age={MAX_AGE_SECONDS}; HttpOnly; SameSite=Lax", cookie_name(port), cookie_value(token))
}

/// Whether the request carries the cookie for this token.
pub fn has_cookie(headers: &HeaderMap, port: u16, token: &str) -> bool {
    let (name, value) = (cookie_name(port), cookie_value(token));
    headers.get_all(header::COOKIE).iter().filter_map(|line| line.to_str().ok()).flat_map(|line| line.split(';')).any(|pair| {
        let Some((n, v)) = pair.split_once('=') else { return false };
        n.trim() == name && same(v.trim().as_bytes(), value.as_bytes())
    })
}

/// Equal, in a time that does not say where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Whether the request was made by this server's own page, or by the user
/// opening an address — and not by a page of another site, which the
/// browser would send the cookie along with all the same. `socket`: the
/// request is a WebSocket's.
///
/// - `Origin`, where the browser says it (every WebSocket, every request
///   that is not a plain read): it is this server's — the host and port
///   the request itself names in `Host`.
/// - Without `Origin`: only a read (GET, HEAD), never a WebSocket. Where
///   the browser says where the request comes from (`Sec-Fetch-Site`), it
///   comes from this origin or from the user (an address typed, a
///   bookmark); from another site only as the opening of a page
///   (a link followed), which shows that site nothing.
pub fn from_own_page(method: &Method, headers: &HeaderMap, socket: bool) -> bool {
    if let Some(origin) = text(headers, "origin") {
        let Some(host) = text(headers, "host") else { return false };
        let named = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
        return named.is_some_and(|named| named.eq_ignore_ascii_case(host));
    }
    if socket || !(method == Method::GET || method == Method::HEAD) {
        return false;
    }
    match text(headers, "sec-fetch-site") {
        None | Some("same-origin") | Some("none") => true,
        Some(_) => text(headers, "sec-fetch-mode") == Some("navigate") && text(headers, "sec-fetch-dest") == Some("document"),
    }
}

/// The parameters of the page's address that the gate carries over to the
/// page it opens: everything that was asked for (`session`, `perf`, …)
/// but the token. Encoded again, as a query without the `?`.
pub fn carried(query: Option<&str>) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if name != "token" && name != "next" {
            out.append_pair(&name, &value);
        }
    }
    out.finish()
}

/// The page's address with what the gate carried over.
pub fn page_address(carried_query: &str) -> String {
    let carried = carried(Some(carried_query));
    if carried.is_empty() {
        "/".to_string()
    } else {
        format!("/?{carried}")
    }
}

/// What the gate shows (Issue #241).
#[derive(Debug, Clone, Default)]
pub struct Gate {
    /// What the page was asked for, as [`carried`] gives it.
    pub next: String,
    /// A token was given, and it was not the one.
    pub refused: bool,
    /// The config file of this server, as it is on this machine.
    pub config_path: Option<String>,
    /// The tray's menu is there to copy the token from.
    pub tray: bool,
    /// `browser-terminal copy-token` works on this system.
    pub command: bool,
}

/// `&`, `<`, `>`, `"` and `'` as text in HTML and in an attribute.
pub fn html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Where the gate's form goes (`POST`): the token in the body, not in an
/// address.
pub const GATE_ROUTE: &str = "/auth";

/// The colours, the type and the button of the product's page
/// (`src/ui.html`: the same names, the same values), in both themes. The
/// theme is the one the page's settings keep in this browser
/// (`bt.theme`), read before anything is painted, as the page does.
const GATE_HEAD: &str = r#"<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>browser-terminal</title>
<script>
(function () {
  try {
    if (localStorage.getItem("bt.theme") === "light") document.documentElement.dataset.theme = "light";
  } catch (e) { /* (no storage in this browser: the usual look) */ }
})();
</script>
<style>
  :root {
    color-scheme: dark;
    --bg: #0c0f14; --panel: #12161d; --border: #232a35;
    --btn-bg: #1a2029; --btn-border: #2a323f; --btn-hover: #232b36;
    --text: #e6ebf2; --muted: #8a94a3;
    --accent: #4c9aff; --accent-hover: #6cb0ff; --accent-ink: #08111d;
    --err-bg: #2d1418; --err-border: #5c232a; --err-text: #ffb8bd;
    --code-bg: #080a0e; --shadow: rgba(0, 0, 0, 0.5);
  }
  :root[data-theme="light"] {
    color-scheme: light;
    --bg: #ffffff; --panel: #f3f5f8; --border: #d0d7e0;
    --btn-bg: #ffffff; --btn-border: #c3cbd6; --btn-hover: #eaeef3;
    --text: #1b2330; --muted: #57606f;
    --accent: #0969da; --accent-hover: #0550ae; --accent-ink: #ffffff;
    --err-bg: #ffebe9; --err-border: #f1aeb5; --err-text: #82071e;
    --code-bg: #e2e6ec; --shadow: rgba(27, 35, 48, 0.2);
  }
  * { box-sizing: border-box; }
  body { margin: 0; min-height: 100vh; min-height: 100dvh; display: flex; align-items: center; justify-content: center;
         padding: 24px 16px; background: var(--bg); color: var(--text); font-size: 14px; line-height: 1.5;
         font-family: system-ui, -apple-system, "Segoe UI", Roboto,
           "Hiragino Kaku Gothic ProN", "Yu Gothic UI", "Noto Sans JP", sans-serif; }
  main { width: 100%; max-width: 460px; padding: 26px 28px 22px; background: var(--panel);
         border: 1px solid var(--border); border-radius: 10px; box-shadow: 0 12px 32px var(--shadow); }
  .brand { margin: 0 0 14px; font-size: 12.5px; font-weight: 600; letter-spacing: 0.02em; color: var(--muted); }
  h1 { margin: 0 0 6px; font-size: 19px; font-weight: 600; line-height: 1.3; }
  .why { margin: 0 0 18px; color: var(--muted); font-size: 13px; }
  .refused { margin: 0 0 14px; padding: 8px 12px; border-radius: 6px; font-size: 13px;
             background: var(--err-bg); border: 1px solid var(--err-border); color: var(--err-text); }
  label { display: block; margin: 0 0 6px; font-size: 12.5px; font-weight: 600; }
  .field { display: flex; gap: 6px; }
  input[type="password"], input[type="text"] { flex: 1; min-width: 0; font: inherit; font-size: 13.5px; padding: 7px 10px;
         background: var(--btn-bg); color: var(--text); border: 1px solid var(--btn-border); border-radius: 6px; }
  input[aria-invalid="true"] { border-color: var(--err-border); }
  input:focus-visible, button:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
  button { font: inherit; font-size: 12.5px; background: var(--btn-bg); color: var(--text);
           border: 1px solid var(--btn-border); border-radius: 6px; padding: 5px 10px; line-height: 1.3;
           transition: background 0.12s ease, border-color 0.12s ease, color 0.12s ease; }
  button:hover { background: var(--btn-hover); cursor: pointer; }
  .open { display: block; width: 100%; margin: 14px 0 0; padding: 8px 12px; font-size: 13.5px; font-weight: 600;
          background: var(--accent); color: var(--accent-ink); border-color: transparent; }
  .open:hover { background: var(--accent-hover); }
  .where { margin: 22px 0 0; padding: 16px 0 0; border-top: 1px solid var(--border); }
  h2 { margin: 0 0 8px; font-size: 12.5px; font-weight: 600; color: var(--muted); }
  ul { margin: 0; padding: 0; list-style: none; display: flex; flex-direction: column; gap: 8px; font-size: 13px; }
  li b { font-weight: 600; }
  code { font-family: ui-monospace, SFMono-Regular, "Cascadia Mono", Consolas, Menlo, monospace; font-size: 12.5px;
         padding: 1px 5px; border-radius: 4px; background: var(--code-bg); overflow-wrap: anywhere; }
  .path { display: block; margin: 4px 0 0; padding: 5px 8px; user-select: all; }
  .once { margin: 16px 0 0; font-size: 12px; color: var(--muted); }
</style>"#;

/// The gate: the page a browser gets instead of the terminal until it has
/// said the token (Issue #241). It says why, where the token is found on
/// this machine — never the token —, and whether the one that was given
/// was not it.
pub fn page(gate: &Gate) -> String {
    let next = html_text(&gate.next);
    let (refused, invalid) = if gate.refused {
        ("<p class=\"refused\" id=\"refused\" role=\"alert\">That token did not match. Check it and try again.</p>\n", " aria-invalid=\"true\" aria-describedby=\"refused\"")
    } else {
        ("", "")
    };
    let mut ways = String::new();
    if gate.tray {
        let icon = if cfg!(target_os = "macos") { "menu bar" } else { "tray" };
        ways.push_str(&format!("<li>The browser-terminal icon in the {icon} → <b>Copy token</b>, then paste it here.</li>\n"));
    }
    if gate.command {
        ways.push_str("<li>In a terminal: <code>browser-terminal copy-token</code> — copies it to the clipboard.</li>\n");
    }
    match &gate.config_path {
        Some(path) => ways.push_str(&format!(
            "<li>The <code>token</code> value in this server’s config file:<code class=\"path\">{}</code></li>\n",
            html_text(path)
        )),
        None => ways.push_str("<li>The <code>token</code> value in this server’s <code>config.toml</code>.</li>\n"),
    }
    format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\"><head>\n{GATE_HEAD}\n</head>\n\
<body>\n\
<main>\n\
<p class=\"brand\">browser-terminal</p>\n\
<h1>Access token required.</h1>\n\
<p class=\"why\">The token keeps other programs on this computer, and web pages, out of your terminal.</p>\n\
{refused}<form method=\"POST\" action=\"{GATE_ROUTE}\">\n\
<input type=\"hidden\" name=\"next\" value=\"{next}\">\n\
<label for=\"token\">Access token</label>\n\
<div class=\"field\">\n\
<input type=\"password\" id=\"token\" name=\"token\" autocomplete=\"off\" autocapitalize=\"off\" spellcheck=\"false\" required autofocus{invalid}>\n\
<button type=\"button\" id=\"show\" aria-pressed=\"false\">Show</button>\n\
</div>\n\
<button type=\"submit\" class=\"open\">Open terminal</button>\n\
</form>\n\
<section class=\"where\">\n\
<h2>Where to find the token</h2>\n\
<ul>\n{ways}</ul>\n\
</section>\n\
<p class=\"once\">This browser is asked once. After that it is let in without the token, until the token is changed.</p>\n\
</main>\n\
<script>\n\
(function () {{\n\
  var field = document.getElementById(\"token\"), show = document.getElementById(\"show\");\n\
  show.onclick = function () {{\n\
    var shown = field.type === \"password\";\n\
    field.type = shown ? \"text\" : \"password\";\n\
    show.textContent = shown ? \"Hide\" : \"Show\";\n\
    show.setAttribute(\"aria-pressed\", String(shown));\n\
    field.focus();\n\
  }};\n\
}})();\n\
</script>\n\
</body></html>"
    )
}

/// `browser-terminal copy-token [--config <file>]`: the token of the
/// config goes to the clipboard — and nowhere else: not to the console.
/// The lines to say, and the exit code. `copy`: puts a text on the
/// clipboard.
pub fn copy_token_command(args: &[String], default_config: &std::path::Path, copy: impl FnOnce(&str) -> Result<(), String>) -> (Vec<String>, i32) {
    let path = match args {
        [] => default_config.to_path_buf(),
        [flag, path] if flag == "--config" => std::path::PathBuf::from(path),
        _ => return (vec!["usage: browser-terminal copy-token [--config <file>]".to_string()], 2),
    };
    let token = match crate::config::load_existing(&path) {
        Ok(loaded) => loaded.cfg.token,
        // (Without what the file holds: a line of it may be the token.)
        Err(e) => return (vec![format!("copy-token: the config cannot be used ({}): {}", path.display(), e.without_content())], 1),
    };
    match copy(&token) {
        Ok(()) => (vec!["copy-token: the token is on the clipboard".to_string()], 0),
        Err(why) => (vec![format!("copy-token: {why}")], 1),
    }
}

/// `copy-token` as the first argument: answered, and nothing is started.
pub fn answer_copy_token_command() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("copy-token") {
        return;
    }
    let (lines, code) = copy_token_command(&args[1..], &crate::config::default_config_path(), crate::tray::desktop::copy);
    for line in lines {
        if code == 0 {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    }
    std::process::exit(code);
}

/// Whether `browser-terminal copy-token` can work here: the systems the
/// clipboard is written on.
pub const COMMAND_COPIES: bool = cfg!(any(windows, target_os = "macos"));

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(lines: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in lines {
            map.append(axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(), value.parse().unwrap());
        }
        map
    }

    #[test]
    fn the_cookie_is_a_digest_of_the_token_and_another_token_makes_it_worthless() {
        let value = cookie_value("s3cret-token");
        assert_eq!(value.len(), 64);
        assert!(value.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!value.contains("s3cret"));
        assert_eq!(value, cookie_value("s3cret-token"));
        assert_ne!(value, cookie_value("s3cret-token2"));

        let line = set_cookie(8000, "s3cret-token");
        assert_eq!(line, format!("bt_auth_8000={value}; Path=/; Max-Age=34560000; HttpOnly; SameSite=Lax"));
        assert!(!line.contains("s3cret"));

        let with = |cookie: &str| headers(&[("cookie", cookie)]);
        assert!(has_cookie(&with(&format!("bt_auth_8000={value}")), 8000, "s3cret-token"));
        assert!(has_cookie(&with(&format!("theme=dark; bt_auth_8000={value} ; x=1")), 8000, "s3cret-token"));
        assert!(has_cookie(&headers(&[("cookie", "a=b"), ("cookie", &format!("bt_auth_8000={value}"))]), 8000, "s3cret-token"));
        // Another token in the config; another server's cookie (its port);
        // the token itself; nothing.
        assert!(!has_cookie(&with(&format!("bt_auth_8000={value}")), 8000, "changed"));
        assert!(!has_cookie(&with(&format!("bt_auth_8001={value}")), 8000, "s3cret-token"));
        assert!(!has_cookie(&with("bt_auth_8000=s3cret-token"), 8000, "s3cret-token"));
        assert!(!has_cookie(&with("bt_auth_8000="), 8000, "s3cret-token"));
        assert!(!has_cookie(&with("bt_auth_8000"), 8000, "s3cret-token"));
        assert!(!has_cookie(&HeaderMap::new(), 8000, "s3cret-token"));
    }

    #[test]
    fn the_cookie_counts_for_this_servers_own_page_and_not_for_another_sites() {
        let host = ("host", "127.0.0.1:8000");
        let ok = |method: Method, lines: &[(&str, &str)], socket: bool| {
            let mut all = vec![host];
            all.extend_from_slice(lines);
            from_own_page(&method, &headers(&all), socket)
        };
        // The page's own requests.
        assert!(ok(Method::GET, &[("sec-fetch-site", "same-origin")], false));
        assert!(ok(Method::POST, &[("origin", "http://127.0.0.1:8000"), ("sec-fetch-site", "same-origin")], false));
        assert!(ok(Method::DELETE, &[("origin", "http://127.0.0.1:8000")], false));
        assert!(ok(Method::GET, &[("origin", "http://127.0.0.1:8000")], true));
        assert!(ok(Method::GET, &[("origin", "https://127.0.0.1:8000")], true));
        // The user: an address typed, a bookmark, a reload; a link followed
        // from another site; a browser that says nothing about it.
        assert!(ok(Method::GET, &[("sec-fetch-site", "none"), ("sec-fetch-mode", "navigate")], false));
        assert!(ok(Method::GET, &[("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document")], false));
        assert!(ok(Method::GET, &[], false));

        // Another site's page — also another port of this host.
        for other in ["http://evil.example", "http://127.0.0.1:3000", "http://localhost:8000", "null", "127.0.0.1:8000"] {
            assert!(!ok(Method::GET, &[("origin", other)], true), "{other}");
            assert!(!ok(Method::POST, &[("origin", other)], false), "{other}");
            assert!(!ok(Method::GET, &[("origin", other)], false), "{other}");
        }
        for site in ["cross-site", "same-site"] {
            // An image, a script, a frame of that page.
            assert!(!ok(Method::GET, &[("sec-fetch-site", site), ("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "image")], false));
            assert!(!ok(Method::GET, &[("sec-fetch-site", site), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "iframe")], false));
        }
        // What changes something says where it comes from, and a
        // WebSocket does: without that, the cookie is not enough.
        assert!(!ok(Method::POST, &[], false));
        assert!(!ok(Method::PATCH, &[("sec-fetch-site", "same-origin")], false));
        assert!(!ok(Method::GET, &[], true));
        assert!(!from_own_page(&Method::GET, &headers(&[("origin", "http://127.0.0.1:8000")]), true));
    }

    #[test]
    fn the_gate_carries_what_was_asked_for_but_never_the_token() {
        assert_eq!(carried(None), "");
        assert_eq!(carried(Some("")), "");
        assert_eq!(carried(Some("session=abc&perf=1")), "session=abc&perf=1");
        assert_eq!(carried(Some("token=t&session=a%20b&token=u")), "session=a+b");
        assert_eq!(carried(Some("session=%22%3E%3Cscript%3E")), "session=%22%3E%3Cscript%3E");
        assert_eq!(carried(Some("next=x&session=abc")), "session=abc");
        assert_eq!(page_address(""), "/");
        assert_eq!(page_address("token=t"), "/");
        assert_eq!(page_address("session=abc&token=t&perf=1"), "/?session=abc&perf=1");
        // Whatever it holds, it is the page's own address: a path on this server.
        assert!(page_address("//evil.example/&x=http://evil.example").starts_with("/?"));
    }
    /// Issue #241: the gate says why, where the token is found on this
    /// machine, and what was wrong — and never a token.
    #[test]
    fn the_gate_says_where_the_token_is_found_and_never_the_token() {
        let all = Gate {
            next: "session=abc&perf=1".into(),
            refused: false,
            config_path: Some(r"C:\Users\秦 <a&b>\AppData\Roaming\browser-terminal\config.toml".into()),
            tray: true,
            command: true,
        };
        let html = page(&all);
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("Access token required."));
        assert!(html.contains("keeps other programs on this computer, and web pages, out of your terminal"));
        // The form: by POST, with what was asked for; the field.
        assert!(html.contains("<form method=\"POST\" action=\"/auth\">"));
        assert!(html.contains("<input type=\"hidden\" name=\"next\" value=\"session=abc&amp;perf=1\">"));
        assert!(html.contains("name=\"token\" autocomplete=\"off\""));
        assert!(html.contains(" autofocus>"));
        assert!(!html.contains("did not match") && !html.contains("aria-describedby"));
        // The three ways, in this order; the path as it is, as text.
        let (tray, command, config) = (html.find("<b>Copy token</b>").unwrap(), html.find("browser-terminal copy-token").unwrap(), html.find("config file").unwrap());
        assert!(tray < command && command < config);
        assert!(html.contains(r"C:\Users\秦 &lt;a&amp;b&gt;\AppData\Roaming\browser-terminal\config.toml</code>"), "{html}");
        // Both themes, the page's way.
        assert!(html.contains("localStorage.getItem(\"bt.theme\") === \"light\""));
        assert!(html.contains(":root[data-theme=\"light\"]") && html.contains("color-scheme: dark"));

        // The token that was not the one: said, and the field says so.
        let refused = page(&Gate { refused: true, ..all.clone() });
        assert!(refused.contains("role=\"alert\">That token did not match."));
        assert!(refused.contains("autofocus aria-invalid=\"true\" aria-describedby=\"refused\">"));
        assert!(refused.contains("value=\"session=abc&amp;perf=1\""));

        // Only the ways there are on this machine.
        let bare = page(&Gate::default());
        assert!(!bare.contains("Copy token") && !bare.contains("copy-token"));
        assert!(bare.contains("<code>config.toml</code>"));
        assert!(bare.contains("name=\"next\" value=\"\""));
        // What was asked for is text, whatever it holds.
        let odd = page(&Gate { next: "session=\"><script>alert(1)</script>".into(), ..Gate::default() });
        assert!(!odd.contains("<script>alert"), "{odd}");
        assert_eq!(html_text("a&b<c>\"d'"), "a&amp;b&lt;c&gt;&quot;d&#39;");
    }

    /// Issue #241: the command puts the token on the clipboard and says
    /// it nowhere.
    #[test]
    fn copy_token_puts_the_token_on_the_clipboard_and_nowhere_else() {
        let dir = std::env::temp_dir().join(format!("bt-copy-token-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "port = 18000\ntoken = \"s3cret-token\"\n").unwrap();
        let other = dir.join("other.toml");
        std::fs::write(&other, "token = \"another-one\"\n").unwrap();
        let args = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let run = |words: &[&str], default: &std::path::Path| {
            let copied = std::cell::RefCell::new(None);
            let (lines, code) = copy_token_command(&args(words), default, |text| {
                *copied.borrow_mut() = Some(text.to_string());
                Ok(())
            });
            (lines.join("\n"), code, copied.into_inner())
        };

        let (said, code, copied) = run(&[], &config);
        assert_eq!((code, copied.as_deref()), (0, Some("s3cret-token")));
        assert_eq!(said, "copy-token: the token is on the clipboard");
        let (said, code, copied) = run(&["--config", other.to_str().unwrap()], &config);
        assert_eq!((code, copied.as_deref()), (0, Some("another-one")));
        assert!(!said.contains("another-one"));

        // No config, one that does not read: said without what it holds.
        let (said, code, copied) = run(&[], &dir.join("none.toml"));
        assert_eq!((code, copied), (1, None));
        assert!(said.starts_with("copy-token: the config cannot be used"), "{said}");
        std::fs::write(&config, "token = \"s3cret-token\" trailing\n").unwrap();
        let (said, code, copied) = run(&[], &config);
        assert_eq!((code, copied), (1, None));
        assert!(!said.contains("s3cret"), "{said}");
        // The clipboard did not take it; a wrong use.
        std::fs::write(&config, "token = \"s3cret-token\"\n").unwrap();
        let (lines, code) = copy_token_command(&[], &config, |_| Err("the clipboard did not take the text".to_string()));
        assert_eq!((lines.join(""), code), ("copy-token: the clipboard did not take the text".to_string(), 1));
        assert_eq!(run(&["--what"], &config).1, 2);
        assert_eq!(run(&["--config"], &config).1, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
